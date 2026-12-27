//! OpenPGP packet framing (RFC 4880 section 4) as `pgp-decrypt.c` reads it and `pgp-encrypt.c`
//! writes it.

use super::{Error, Fault};

/// PG `MAX_CHUNK`.
const MAX_CHUNK: usize = 16 * 1024 * 1024;

pub(super) enum Length {
    Fixed(usize),
    /// A part of a packet; another length follows it.
    Partial(usize),
    /// An old-format packet that lasts as long as what holds it.
    Open,
}

pub(super) struct Reader<'a> {
    pub data: &'a [u8],
    pub at: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Reader { data, at: 0 }
    }

    pub(super) fn byte(&mut self) -> Result<u8, Error> {
        let b = *self.data.get(self.at).ok_or(Fault::CorruptData)?;
        self.at += 1;
        Ok(b)
    }

    pub(super) fn fixed<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let mut out = [0; N];
        out.copy_from_slice(self.take_exact(N)?);
        Ok(out)
    }

    pub(super) fn take_exact(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let found = self.take(n);
        if found.len() < n {
            return Err(Fault::CorruptData.into());
        }
        Ok(found)
    }

    /// Up to `n` bytes.
    pub(super) fn take(&mut self, n: usize) -> &'a [u8] {
        let data = self.data;
        let end = self.at.saturating_add(n).min(data.len());
        let out = &data[self.at..end];
        self.at = end;
        out
    }

    pub(super) fn rest(&mut self) -> &'a [u8] {
        self.take(usize::MAX)
    }

    fn number(&mut self, bytes: usize) -> Result<usize, Error> {
        (0..bytes).try_fold(0, |n, _| Ok((n << 8) | usize::from(self.byte()?)))
    }

    fn new_length(&mut self, debug: &mut dyn FnMut(&str)) -> Result<Length, Error> {
        let b = self.byte()?;
        let (length, partial) = match b {
            0..=191 => (usize::from(b), false),
            192..=223 => (((usize::from(b) - 192) << 8) + 192 + usize::from(self.byte()?), false),
            255 => (self.number(4)?, false),
            _ => (1 << (b & 0x1f), true),
        };
        if length > MAX_CHUNK {
            debug("parse_new_len: weird length");
            return Err(Fault::CorruptData.into());
        }
        Ok(if partial { Length::Partial(length) } else { Length::Fixed(length) })
    }

    /// The tag and length of the next packet, `None` at the end.
    pub(super) fn header(&mut self, allow_open: bool, debug: &mut dyn FnMut(&str)) -> Result<Option<(u8, Length)>, Error> {
        let Some(&first) = self.data.get(self.at) else { return Ok(None) };
        self.at += 1;
        if first & 0x80 == 0 {
            debug("pgp_parse_pkt_hdr: not pkt hdr");
            return Err(Fault::CorruptData.into());
        }
        if first & 0x40 != 0 {
            return Ok(Some((first & 0x3f, self.new_length(debug)?)));
        }
        let tag = (first >> 2) & 0x0f;
        let length = match first & 3 {
            3 if allow_open => Length::Open,
            3 => return Err(Fault::CorruptData.into()),
            kind => {
                let length = self.number(1 << kind)?;
                if length > MAX_CHUNK {
                    debug("parse_old_len: weird length");
                    return Err(Fault::CorruptData.into());
                }
                Length::Fixed(length)
            }
        };
        Ok(Some((tag, length)))
    }

    /// The body of the packet whose header was just read. A packet cut short is as long as what
    /// there is of it.
    pub(super) fn body(&mut self, mut length: Length, debug: &mut dyn FnMut(&str)) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        loop {
            match length {
                Length::Fixed(n) => {
                    out.extend_from_slice(self.take(n));
                    return Ok(out);
                }
                Length::Open => {
                    out.extend_from_slice(self.rest());
                    return Ok(out);
                }
                Length::Partial(n) => {
                    out.extend_from_slice(self.take(n));
                    length = self.new_length(debug)?;
                }
            }
        }
    }
}

/// PG `render_newlen`.
fn length(out: &mut Vec<u8>, n: usize) {
    match n {
        0..=191 => out.push(n as u8),
        192..=8383 => out.extend_from_slice(&[(((n - 192) >> 8) + 192) as u8, (n - 192) as u8]),
        _ => {
            out.push(255);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }
}

/// A packet with its length in front.
pub(super) fn packet(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(0xc0 | tag);
    length(out, body.len());
    out.extend_from_slice(body);
}

/// A packet written in parts of 16 KiB, as PostgreSQL streams data.
pub(super) fn stream(out: &mut Vec<u8>, tag: u8, mut body: &[u8]) {
    const PART: u8 = 14;
    out.push(0xc0 | tag);
    while body.len() >= 1 << PART {
        out.push(0xe0 | PART);
        let (part, rest) = body.split_at(1 << PART);
        out.extend_from_slice(part);
        body = rest;
    }
    length(out, body.len());
    out.extend_from_slice(body);
}
