//! Reading a message (`pgp-decrypt.c`, `pgp-compress.c`, `pgp-pubdec.c`).

use super::algo::{block_size, count_of, key_size, Cfb, S2k};
use super::packet::{Length, Reader};
use super::{failed, key, Error, Expect, Fault, Options, Secret, Session};
use pgarbor_common::PgError;
use sha1::{Digest, Sha1};

/// The most a compressed message may unpack to: what a `bytea` can hold.
const LIMIT: usize = 0x3fff_ffff;

struct Message<'a> {
    session: &'a Session<'a>,
    options: &'a mut Options,
    debug: bool,
    session_key: Vec<u8>,
    s2k_cipher: u8,
    corrupt_prefix: bool,
    unsupported_compression: bool,
    unexpected_binary: bool,
    out: Vec<u8>,
}

/// How the end of a packet stream is checked for changes.
#[derive(Clone, Copy, PartialEq)]
enum Check {
    None,
    /// The stream ends in a modification detection code packet over `plain`.
    Required,
}

impl Message<'_> {
    fn say(&self, message: &str) {
        if self.debug {
            (self.session.notice)(PgError::notice(format!("dbg: {message}")));
        }
    }

    fn corrupt<T>(&self, why: &str) -> Result<T, Error> {
        self.say(why);
        Err(Fault::CorruptData.into())
    }

    fn header(&self, r: &mut Reader, open: bool) -> Result<Option<(u8, Length)>, Error> {
        r.header(open, &mut |m| self.say(m))
    }

    fn body(&self, r: &mut Reader, length: Length) -> Result<Vec<u8>, Error> {
        r.body(length, &mut |m| self.say(m))
    }

    fn literal(&mut self, body: &[u8]) -> Result<(), Error> {
        let mut r = Reader::new(body);
        let kind = r.byte()?;
        let name = usize::from(r.byte()?);
        if r.take(name).len() < name || r.take(4).len() < 4 {
            return self.corrupt("parse_literal_data: unexpected eof");
        }
        if self.options.text && kind != b't' && kind != b'u' {
            self.say(&format!("parse_literal_data: data type={}", char::from(kind)));
            self.unexpected_binary = true;
        }
        self.options.unicode = kind == b'u';
        let data = r.rest();
        if self.options.text && self.options.crlf {
            let mut bytes = data.iter().peekable();
            while let Some(&b) = bytes.next() {
                if !(b == b'\r' && bytes.peek() == Some(&&b'\n')) {
                    self.out.push(b);
                }
            }
        } else {
            self.out.extend_from_slice(data);
        }
        Ok(())
    }

    fn compressed(&mut self, body: &[u8]) -> Result<(), Error> {
        let mut r = Reader::new(body);
        let kind = r.byte()?;
        self.options.compress = i32::from(kind);
        let data = r.rest();
        match kind {
            0 => self.packets(data, 0, false, Check::None),
            1 | 2 => {
                let plain = self.inflate(data, kind == 2)?;
                self.packets(&plain, 0, false, Check::None)
            }
            3 => {
                self.say("parse_compressed_data: bzip2 unsupported");
                self.unsupported_compression = true;
                Ok(())
            }
            _ => self.corrupt("parse_compressed_data: unknown compr type"),
        }
    }

    fn inflate(&self, data: &[u8], zlib: bool) -> Result<Vec<u8>, Error> {
        use miniz_oxide::inflate::stream::{inflate, InflateState};
        use miniz_oxide::{DataFormat, MZFlush, MZStatus};
        let mut state = InflateState::new_boxed(if zlib { DataFormat::Zlib } else { DataFormat::Raw });
        let mut buffer = vec![0; 1 << 16];
        let (mut out, mut at) = (Vec::new(), 0);
        loop {
            (self.session.check_interrupts)()?;
            let step = inflate(&mut state, &data[at..], &mut buffer, MZFlush::None);
            at += step.bytes_consumed;
            out.extend_from_slice(&buffer[..step.bytes_written]);
            if out.len() > LIMIT {
                return Err(Fault::Compression.into());
            }
            match step.status {
                Ok(MZStatus::StreamEnd) if at < data.len() => {
                    return self.corrupt("decompress_read: extra bytes after end of stream")
                }
                Ok(MZStatus::StreamEnd) => return Ok(out),
                Ok(_) if step.bytes_consumed > 0 || step.bytes_written > 0 => {}
                _ => return self.corrupt("decompress_read: inflate error: -5"),
            }
        }
    }

    /// The literal or compressed packet in `plain` from `start` on.
    fn packets(&mut self, plain: &[u8], start: usize, may_compress: bool, check: Check) -> Result<(), Error> {
        let mut r = Reader::new(plain);
        r.at = start.min(plain.len());
        let (mut got_data, mut got_code, mut open) = (false, false, false);
        while let Some((tag, length)) = self.header(&mut r, true)? {
            if got_code {
                return self.corrupt("process_data_packets: data after mdc");
            }
            // A packet without a length hides the code in the last 22 bytes of the stream.
            let mut hidden = None;
            let body = match (length, check) {
                (Length::Open, Check::Required) => {
                    open = true;
                    let rest = r.rest();
                    let at = rest.len().checked_sub(22).ok_or(Fault::CorruptData)?;
                    hidden = Some((plain.len() - 22, &rest[at..]));
                    rest[..at].to_vec()
                }
                (length, _) => self.body(&mut r, length)?,
            };
            match tag {
                11 => {
                    got_data = true;
                    self.literal(&body)?;
                }
                8 if !may_compress => return self.corrupt("process_data_packets: unexpected compression"),
                8 if got_data => return self.corrupt("process_data_packets: only one cmpr pkt allowed"),
                8 => {
                    got_data = true;
                    self.compressed(&body)?;
                }
                19 if check == Check::None => return self.corrupt("process_data_packets: unexpected MDC"),
                19 => {
                    let at = r.at - body.len();
                    if body.len() != 20 {
                        return self.corrupt("mdc_finish: read failed, res=0");
                    }
                    if Sha1::digest(&plain[..at]).as_slice() != body.as_slice() {
                        return self.corrupt("mdc_finish: mdc failed");
                    }
                    got_code = true;
                }
                _ => return self.corrupt(&format!("process_data_packets: unexpected pkt tag={tag}")),
            }
            if let Some((at, code)) = hidden {
                if code[0] != 0xd3 || code[1] != 0x14 {
                    return self.corrupt("mdcbuf_finish: bad MDC pkt hdr");
                }
                if Sha1::digest(&plain[..at + 2]).as_slice() != &code[2..] {
                    return self.corrupt("mdcbuf_finish: MDC does not match");
                }
            }
        }
        if !got_data {
            return self.corrupt("process_data_packets: no data");
        }
        if check == Check::Required && !got_code && !open {
            return self.corrupt("process_data_packets: got no mdc");
        }
        Ok(())
    }

    fn data(&mut self, body: &[u8], with_code: bool) -> Result<(), Error> {
        let mut r = Reader::new(body);
        if with_code && r.byte()? != 1 {
            return self.corrupt("parse_symenc_mdc_data: pkt ver != 1");
        }
        let ignore = self.options.ignore_cipher_failure;
        let cfb = Cfb::new(self.options.cipher, &self.session_key)?;
        let plain = cfb.run(r.rest(), &[], true, !with_code, ignore)?;
        let size = block_size(self.options.cipher);
        let Some(prefix) = plain.get(..size + 2) else {
            return self.corrupt("prefix_init: short read");
        };
        // Reported at the very end, so as not to tell a wrong key early.
        if prefix[size - 2..size] != prefix[size..] {
            self.say("prefix_init: corrupt prefix");
            self.corrupt_prefix = true;
        }
        self.packets(&plain, size + 2, true, if with_code { Check::Required } else { Check::None })
    }

    fn password_key(&mut self, body: &[u8], password: &[u8]) -> Result<(), Error> {
        let mut r = Reader::new(body);
        let version = r.byte()?;
        self.s2k_cipher = r.byte()?;
        if version != 4 {
            return self.corrupt("bad key pkt ver");
        }
        let s2k = S2k::read(&mut r)?;
        self.options.s2k_mode = i32::from(s2k.mode);
        self.options.s2k_count = count_of(s2k.count_byte) as i32;
        self.options.s2k_digest = s2k.digest;
        let derived = s2k.key(self.s2k_cipher, password)?;
        let rest = r.take(34);
        if rest.is_empty() {
            self.options.cipher = self.s2k_cipher;
            self.session_key = derived;
            self.options.session_key = false;
            return Ok(());
        }
        if !(17..=33).contains(&rest.len()) {
            return self.corrupt("expect key, but bad data");
        }
        self.options.session_key = true;
        let cfb = Cfb::new(self.s2k_cipher, &derived)?;
        let plain = cfb.run(rest, &[], true, false, self.options.ignore_cipher_failure)?;
        let [cipher, key @ ..] = plain.as_slice() else { return self.corrupt("expect key, but bad data") };
        self.options.cipher = *cipher;
        self.session_key = key.to_vec();
        if key_size(*cipher) != key.len() {
            return self.corrupt(&format!(
                "sesskey bad len: algo={cipher}, expected={}, got={}",
                key_size(*cipher),
                key.len()
            ));
        }
        Ok(())
    }

    fn message(&mut self, secret: &Secret, public: Option<&key::Key>, data: &[u8]) -> Result<(), Error> {
        let mut r = Reader::new(data);
        let (mut got_key, mut got_data) = (false, false);
        while let Some((tag, length)) = self.header(&mut r, false)? {
            let body = self.body(&mut r, length)?;
            match tag {
                10 => {}
                1 => {
                    if got_key {
                        self.say("pgp_decrypt: using first of several keys");
                    } else {
                        got_key = true;
                        let Some(key) = public else {
                            return Err(failed("pgcrypto bug").into());
                        };
                        let (cipher, session_key) = key.unwrap(&body, &mut |m| self.say(m))?;
                        self.options.cipher = cipher;
                        self.session_key = session_key;
                    }
                }
                3 => {
                    if got_key {
                        self.say("pgp_decrypt: using first of several keys");
                    } else {
                        got_key = true;
                        let password: &[u8] = match secret {
                            Secret::Symmetric(password) => password,
                            Secret::Public { .. } => b"",
                        };
                        self.password_key(&body, password)?;
                    }
                }
                9 | 18 => {
                    if !got_key {
                        return self.corrupt("pgp_decrypt: have data but no key");
                    }
                    if got_data {
                        return self.corrupt("pgp_decrypt: got second data packet");
                    }
                    got_data = true;
                    self.options.disable_mdc = tag == 9;
                    self.data(&body, tag == 18)?;
                }
                _ => return self.corrupt(&format!("pgp_decrypt: unknown tag: 0x{tag:02x}")),
            }
        }
        if !got_data || self.corrupt_prefix {
            return Err(Fault::CorruptData.into());
        }
        if self.unsupported_compression {
            return Err(Fault::UnsupportedCompression.into());
        }
        if self.unexpected_binary {
            return Err(Fault::NotText.into());
        }
        Ok(())
    }
}

pub(super) fn decrypt(
    session: &Session,
    options: &mut Options,
    expect: &Expect,
    secret: &Secret,
    data: &[u8],
) -> Result<Vec<u8>, Error> {
    let public = match secret {
        Secret::Public { key, password } => Some(key::read(key, *password, true)?),
        Secret::Symmetric(password) if password.is_empty() => return Err(Fault::Argument.into()),
        Secret::Symmetric(_) => None,
    };
    let mut message = Message {
        session,
        options,
        debug: expect.debug,
        session_key: Vec::new(),
        s2k_cipher: 0,
        corrupt_prefix: false,
        unsupported_compression: false,
        unexpected_binary: false,
        out: Vec::new(),
    };
    let result = message.message(secret, public.as_ref(), data);
    let o = &*message.options;
    // In the order PostgreSQL compares them, whichever order they were written in.
    const CHECKED: [&str; 9] = [
        "cipher_algo", "s2k_mode", "s2k_count", "s2k_digest_algo", "use_sess_key", "s2k_cipher_algo", "disable_mdc",
        "compress_algo", "unicode_mode",
    ];
    for name in CHECKED {
        let Some(&(_, wanted)) = expect.wanted.iter().rev().find(|(n, _)| *n == name) else { continue };
        let got = i64::from(match name {
            "cipher_algo" => i32::from(o.cipher),
            "disable_mdc" => i32::from(o.disable_mdc),
            "use_sess_key" => i32::from(o.session_key),
            "s2k_mode" => o.s2k_mode,
            "s2k_count" => o.s2k_count,
            "s2k_digest_algo" => i32::from(o.s2k_digest),
            "s2k_cipher_algo" if o.session_key => i32::from(message.s2k_cipher),
            "compress_algo" => o.compress,
            "unicode_mode" => i32::from(o.unicode),
            _ => continue,
        });
        if wanted >= 0 && wanted != got {
            (session.notice)(PgError::notice(format!("pgp_decrypt: unexpected {name}: expected {wanted} got {got}")));
        }
    }
    result?;
    Ok(message.out)
}
