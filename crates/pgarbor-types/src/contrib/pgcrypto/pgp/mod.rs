//! The `pgp_*` functions of pgcrypto: OpenPGP messages (RFC 4880).

mod algo;
mod decrypt;
mod encrypt;
mod key;
mod packet;

use super::{failed, Session};
use crate::datum::Datum;
use pgarbor_common::{PgError, Result};

/// PG's `PXE_*` error codes.
#[derive(Clone, Copy)]
pub(super) enum Fault {
    CorruptData,
    CipherInit,
    Argument,
    UnsupportedCompression,
    UnsupportedCipher,
    UnsupportedHash,
    Compression,
    NotText,
    UnexpectedPacket,
    Math,
    ShortElgamalKey,
    KeyTooBig,
    UnknownPublicAlgorithm,
    WrongKey,
    MultipleKeys,
    ExpectPublicKey,
    ExpectSecretKey,
    NotVersion4,
    CorruptKeyPacket,
    NoUsableKey,
    NeedPassword,
    BadS2kMode,
    MultipleSubkeys,
}

pub(super) struct Error(PgError);

impl From<PgError> for Error {
    fn from(e: PgError) -> Error {
        Error(e)
    }
}

impl From<Fault> for Error {
    fn from(f: Fault) -> Error {
        Error(failed(match f {
            Fault::CorruptData => "Wrong key or corrupt data",
            Fault::CipherInit => "encrypt error: Cipher cannot be initialized",
            Fault::Argument => "Illegal argument to function",
            Fault::UnsupportedCompression => "Unsupported compression algorithm",
            Fault::UnsupportedCipher => "Unsupported cipher algorithm",
            Fault::UnsupportedHash => "Unsupported digest algorithm",
            Fault::Compression => "Compression error",
            Fault::NotText => "Not text data",
            Fault::UnexpectedPacket => "Unexpected packet in key data",
            Fault::Math => "Math operation failed",
            Fault::ShortElgamalKey => "Elgamal keys must be at least 1024 bits long",
            Fault::KeyTooBig => "Session key too big",
            Fault::UnknownPublicAlgorithm => "Unknown public-key encryption algorithm",
            Fault::WrongKey => "Wrong key",
            Fault::MultipleKeys => "Several keys given - pgcrypto does not handle keyring",
            Fault::ExpectPublicKey => "Refusing to encrypt with secret key",
            Fault::ExpectSecretKey => "Cannot decrypt with public key",
            Fault::NotVersion4 => "Only V4 key packets are supported",
            Fault::CorruptKeyPacket => "Corrupt key packet",
            Fault::NoUsableKey => "No encryption key found",
            Fault::NeedPassword => "Need password for secret key",
            Fault::BadS2kMode => "Bad S2K mode",
            Fault::MultipleSubkeys => "Several subkeys not supported",
        }))
    }
}

/// What the message being written or read uses.
struct Options {
    cipher: u8,
    s2k_cipher: Option<u8>,
    s2k_mode: i32,
    s2k_count: i32,
    s2k_digest: u8,
    compress: i32,
    compress_level: i32,
    disable_mdc: bool,
    session_key: bool,
    text: bool,
    unicode: bool,
    crlf: bool,
    ignore_cipher_failure: bool,
}

/// The `debug` and `expect-*` arguments of the module's own tests.
#[derive(Default)]
struct Expect {
    debug: bool,
    wanted: Vec<(&'static str, i64)>,
}

/// C `atoi`.
fn atoi(s: &str) -> i32 {
    let s = s.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (negative, digits) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let n = digits.bytes().take_while(u8::is_ascii_digit).fold(0i64, |n, d| n.saturating_mul(10).saturating_add(i64::from(d - b'0')));
    (if negative { -n } else { n }) as i32
}

impl Options {
    fn new(text: bool) -> Options {
        Options {
            cipher: 7,
            s2k_cipher: None,
            s2k_mode: 3,
            s2k_count: -1,
            s2k_digest: algo::SHA1,
            compress: 0,
            compress_level: 6,
            disable_mdc: false,
            session_key: false,
            text,
            unicode: false,
            crlf: false,
            ignore_cipher_failure: false,
        }
    }

    fn set(&mut self, key: &str, value: &str, expect: &mut Expect) -> std::result::Result<(), Error> {
        let number = atoi(value);
        let flag = number != 0;
        match key {
            "cipher-algo" => self.cipher = algo::cipher_code(value)?,
            "disable-mdc" => self.disable_mdc = flag,
            "sess-key" => self.session_key = flag,
            "s2k-mode" if matches!(number, 0 | 1 | 3) => self.s2k_mode = number,
            "s2k-count" if self.s2k_mode == 3 && (1024..=65_011_712).contains(&number) => self.s2k_count = number,
            "s2k-digest-algo" => self.s2k_digest = algo::digest_code(value)?,
            "s2k-cipher-algo" => self.s2k_cipher = Some(algo::cipher_code(value)?),
            "compress-algo" if (0..=3).contains(&number) => self.compress = number,
            "compress-level" if (0..=9).contains(&number) => self.compress_level = number,
            "convert-crlf" => self.crlf = flag,
            "unicode-mode" => self.unicode = flag,
            "ignore-cipher-failure" => self.ignore_cipher_failure = flag,
            "debug" => expect.debug = flag,
            _ => {
                let name = match key {
                    "expect-cipher-algo" => "cipher_algo",
                    "expect-disable-mdc" => "disable_mdc",
                    "expect-sess-key" => "use_sess_key",
                    "expect-s2k-mode" => "s2k_mode",
                    "expect-s2k-count" => "s2k_count",
                    "expect-s2k-digest-algo" => "s2k_digest_algo",
                    "expect-s2k-cipher-algo" => "s2k_cipher_algo",
                    "expect-compress-algo" => "compress_algo",
                    "expect-unicode-mode" => "unicode_mode",
                    _ => return Err(Fault::Argument.into()),
                };
                let value = match name {
                    "cipher_algo" | "s2k_cipher_algo" => algo::cipher_code(value).map_or(-1, i64::from),
                    "s2k_digest_algo" => algo::digest_code(value).map_or(-1, i64::from),
                    _ => i64::from(number),
                };
                expect.wanted.push((name, value));
            }
        }
        Ok(())
    }

    /// PG `parse_args`: `key=value` pairs separated by commas.
    fn parse(&mut self, args: &str, expect: &mut Expect) -> std::result::Result<(), Error> {
        let text = args.split('\0').next().unwrap_or_default().to_ascii_lowercase();
        let blank = |c: char| matches!(c, ' ' | '\t' | '\n');
        // A word, and what follows it and the blanks after it.
        let word = |p: &'_ str| -> (usize, usize) {
            let start = p.len() - p.trim_start_matches(blank).len();
            let rest = &p[start..];
            let len = match rest.starts_with(['=', ',']) {
                true => 1,
                false => rest.find(|c| blank(c) || c == '=' || c == ',').unwrap_or(rest.len()),
            };
            (start, start + len)
        };
        let after = |p: &'_ str, end: usize| p.len() - p[end..].trim_start_matches(blank).len();
        let mut p = text.as_str();
        while !p.is_empty() {
            let (start, end) = word(p);
            let key = &p[start..end];
            p = &p[after(p, end)..];
            p = p.strip_prefix('=').ok_or(Fault::Argument)?;
            let (start, end) = word(p);
            let value = &p[start..end];
            p = &p[after(p, end)..];
            if !p.is_empty() {
                p = p.strip_prefix(',').ok_or(Fault::Argument)?;
            }
            if key.is_empty() || value.is_empty() {
                return Err(Fault::Argument.into());
            }
            self.set(key, value, expect)?;
        }
        Ok(())
    }
}

enum Secret<'a> {
    Symmetric(&'a [u8]),
    Public { key: &'a [u8], password: Option<&'a [u8]> },
}

fn bytes_of<'a>(session: &Session, args: &'a [Datum], i: usize) -> Result<std::borrow::Cow<'a, [u8]>> {
    super::bytes(session, args, i)
}

pub(super) fn call(session: &Session, symbol: &str, args: &[Datum]) -> Result<Option<super::Output>> {
    if symbol == "pgp_key_id_w" {
        let id = key::key_id(&bytes_of(session, args, 0)?).map_err(|e| e.0)?;
        return super::scalar(Datum::Text(id));
    }
    // pgp_{sym,pub}_{encrypt,decrypt}_{text,bytea}
    let mut parts = symbol.split('_').skip(1);
    let (Some(kind), Some(direction), Some(form)) = (parts.next(), parts.next(), parts.next()) else {
        return Ok(None);
    };
    let (public, decrypting, text) = (kind == "pub", direction == "decrypt", form == "text");
    let mut data = bytes_of(session, args, 0)?;
    let key = bytes_of(session, args, 1)?;
    // A secret key may have a password before the options.
    let with_password = public && decrypting;
    let password = if with_password && args.len() > 2 { Some(bytes_of(session, args, 2)?) } else { None };
    let at = if with_password { 3 } else { 2 };
    let options_text = if args.len() > at { Some(super::text(args, at)?) } else { None };
    let secret = match public {
        true => Secret::Public { key: &key, password: password.as_deref() },
        false => Secret::Symmetric(&key),
    };
    let mut options = Options::new(text);
    let mut expect = Expect::default();
    if let Some(args) = options_text {
        options.parse(args, &mut expect).map_err(|e| e.0)?;
    }
    // In unicode mode the message holds UTF-8 whatever the database is encoded in.
    if options.unicode && text && !decrypting {
        data = std::borrow::Cow::Borrowed(super::text(args, 0)?.as_bytes());
    }
    let out = if decrypting {
        decrypt::decrypt(session, &mut options, &expect, &secret, &data)
    } else {
        encrypt::encrypt(&options, &secret, &data)
    };
    let out = out.map_err(|e| e.0)?;
    match decrypting && text {
        // A `String` holds any character, so there is nothing to convert from UTF-8 to.
        true if options.unicode => {
            super::scalar(Datum::Text(crate::text::io::verify_utf8(&out)?.to_string()))
        }
        true => super::string(session, out),
        false => super::bytea(out),
    }
}
