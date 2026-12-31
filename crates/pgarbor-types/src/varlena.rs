//! The bytes PostgreSQL 18 stores for a value of variable length, and its two compression methods.
//!
//! TOAST tables show these bytes (`chunk_data`), and how well they compress decides where a value is
//! kept. All numbers are little-endian, as on the platforms PostgreSQL is mostly run on.
use pgarbor_common::{Oid, Result};

use crate::context::TypeEnv;
use crate::datum::Datum;
use crate::geometry::{bounding_box, Geo, Point};
use crate::json::Jsonb;
use crate::numeric::funcs::nbase_groups;
use crate::numeric::Numeric;
use crate::oids;
use crate::physical::{align_up, max_align, Shape};

/// A column compression method (`attcompression`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Compression {
    #[default]
    Pglz,
    Lz4,
}

impl Compression {
    /// From `pg_attribute.attcompression`: `p` or `l`.
    pub fn from_char(c: u8) -> Option<Compression> {
        match c {
            b'p' => Some(Compression::Pglz),
            b'l' => Some(Compression::Lz4),
            _ => None,
        }
    }

    /// From a value of `default_toast_compression`.
    pub fn from_name(name: &str) -> Option<Compression> {
        match name {
            "pglz" => Some(Compression::Pglz),
            "lz4" => Some(Compression::Lz4),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Compression::Pglz => "pglz",
            Compression::Lz4 => "lz4",
        }
    }

    /// `raw` compressed, after the word that holds its length and the method. `None` when that saves
    /// too little (`toast_compress_datum`).
    pub fn compress(self, raw: &[u8]) -> Option<Vec<u8>> {
        let (method, data) = match self {
            Compression::Pglz => (0, pglz_compress(raw, false)?),
            Compression::Lz4 => (1, lz4(raw)),
        };
        let length = u32::try_from(raw.len()).ok().filter(|n| n >> 30 == 0)?;
        if data.len() + 8 >= raw.len().saturating_sub(2) {
            return None;
        }
        let mut out = Vec::with_capacity(data.len() + 4);
        out.extend_from_slice(&(length | (method << 30)).to_le_bytes());
        out.extend_from_slice(&data);
        Some(out)
    }
}

/// The content of the varlena value `d`, without its length header. `None` for a value
/// whose stored form is not known here.
pub fn content(env: &dyn TypeEnv, d: &Datum) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    match d {
        Datum::Text(s) | Datum::Json(s) => return Ok(Some(s.as_bytes().to_vec())),
        Datum::Bytea(b) => return Ok(Some(b.clone())),
        Datum::Bits(b) => {
            out.extend_from_slice(&b.len().to_le_bytes());
            out.extend_from_slice(b.bytes());
        }
        Datum::Numeric(n) => numeric(n, &mut out),
        Datum::Jsonb(j) => {
            // Positions count from the start of the value, header included.
            out.extend_from_slice(&[0; 4]);
            let entry = match j {
                Jsonb::Array(_) | Jsonb::Object(_) => jsonb(j, &mut out),
                scalar => {
                    out.extend_from_slice(&(JB_ARRAY | JB_SCALAR | 1).to_le_bytes());
                    out.extend_from_slice(&[0; 4]);
                    jsonb(scalar, &mut out).inspect(|&entry| put_u32(&mut out, 8, entry | JENTRY_HAS_OFF))
                }
            };
            let Some(_) = entry else { return Ok(None); };
            out.drain(..4);
        }
        Datum::Array(a) => {
            let elem = Shape::of(env, a.elem)?;
            let bitmap = if a.items.iter().any(Datum::is_null) { a.items.len().div_ceil(8) } else { 0 };
            let start = max_align(16 + 8 * a.dims.len() + bitmap);
            let Ok(ndims) = i32::try_from(a.dims.len()) else { return Ok(None); };
            let Ok(start_i32) = i32::try_from(start) else { return Ok(None); };
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&ndims.to_le_bytes());
            out.extend_from_slice(&(if bitmap > 0 { start_i32 } else { 0 }).to_le_bytes());
            out.extend_from_slice(&a.elem.to_le_bytes());
            a.dims.iter().for_each(|(length, _)| out.extend_from_slice(&length.to_le_bytes()));
            a.dims.iter().for_each(|(_, lower)| out.extend_from_slice(&lower.to_le_bytes()));
            if bitmap > 0 {
                let at = out.len();
                out.resize(at + bitmap, 0);
                for (i, _) in a.items.iter().enumerate().filter(|(_, item)| !item.is_null()) {
                    out[at + i / 8] |= 1 << (i % 8);
                }
            }
            if !a.items.is_empty() {
                out.resize(start, 0);
            }
            for item in a.items.iter().filter(|i| !i.is_null()) {
                if elem.len == -1 {
                    let Some(value) = content(env, item)? else { return Ok(None) };
                    let Some(len) = u32::try_from(value.len()).ok().and_then(|n| n.checked_add(4)).filter(|&n| n < (1 << 30)) else {
                        return Ok(None);
                    };
                    out.extend_from_slice(&(len << 2).to_le_bytes());
                    out.extend_from_slice(&value);
                } else {
                    let Some(value) = fixed(a.elem, item).filter(|v| i16::try_from(v.len()) == Ok(elem.len)) else {
                        return Ok(None);
                    };
                    out.extend_from_slice(&value);
                }
                out.resize(align_up(out.len(), elem.align), 0);
            }
            out.drain(..4);
        }
        Datum::TsVector(v) => {
            let Ok(nlex) = i32::try_from(v.lexemes().len()) else { return Ok(None); };
            out.extend_from_slice(&nlex.to_le_bytes());
            let mut words: Vec<u8> = Vec::new();
            for l in v.lexemes() {
                let Some(word_len) = u32::try_from(l.word.len()).ok().filter(|&n| n < (1 << 11)) else { return Ok(None); };
                let Some(word_pos) = u32::try_from(words.len()).ok().filter(|&n| n < (1 << 20)) else { return Ok(None); };
                let entry = u32::from(!l.positions.is_empty()) | (word_len << 1) | (word_pos << 12);
                out.extend_from_slice(&entry.to_le_bytes());
                words.extend_from_slice(l.word.as_bytes());
                if !l.positions.is_empty() {
                    let Ok(npos) = u16::try_from(l.positions.len()) else { return Ok(None); };
                    words.resize(align_up(words.len(), 2), 0);
                    words.extend_from_slice(&npos.to_le_bytes());
                    l.positions.iter().for_each(|p| words.extend_from_slice(&p.to_le_bytes()));
                }
            }
            out.extend_from_slice(&words);
        }
        Datum::Geo(g) => {
            let mut point = |p: &Point| {
                out.extend_from_slice(&p.x.to_le_bytes());
                out.extend_from_slice(&p.y.to_le_bytes());
            };
            match g.as_ref() {
                Geo::Path { closed, points } => {
                    let Ok(npts) = i32::try_from(points.len()) else { return Ok(None); };
                    points.iter().for_each(&mut point);
                    let head = [npts, i32::from(*closed), 0];
                    out.splice(..0, head.iter().flat_map(|n| n.to_le_bytes()));
                }
                Geo::Polygon(points) => {
                    let Ok(npts) = i32::try_from(points.len()) else { return Ok(None); };
                    let bounds = bounding_box(points);
                    [&bounds.high, &bounds.low].into_iter().chain(points).for_each(&mut point);
                    out.splice(..0, npts.to_le_bytes());
                }
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(out))
}

/// The bytes of a value of fixed length.
fn fixed(ty: Oid, d: &Datum) -> Option<Vec<u8>> {
    Some(match d {
        Datum::Bool(b) => vec![u8::from(*b)],
        Datum::Char(c) => vec![*c],
        Datum::Int2(n) => n.to_le_bytes().to_vec(),
        Datum::Int4(n) | Datum::Date(n) => n.to_le_bytes().to_vec(),
        Datum::Oid(n) => n.to_le_bytes().to_vec(),
        Datum::Int8(n) | Datum::Time(n) | Datum::Timestamp(n) | Datum::TimestampTz(n) if ty != oids::TID => {
            n.to_le_bytes().to_vec()
        }
        Datum::Float4(n) => n.to_le_bytes().to_vec(),
        Datum::Float8(n) => n.to_le_bytes().to_vec(),
        Datum::Uuid(u) => u.to_vec(),
        Datum::MacAddr(m) => m.to_vec(),
        Datum::MacAddr8(m) => m.to_vec(),
        Datum::Interval(i) => {
            let mut out = i.micros.to_le_bytes().to_vec();
            out.extend_from_slice(&i.days.to_le_bytes());
            out.extend_from_slice(&i.months.to_le_bytes());
            out
        }
        Datum::Text(s) if ty == oids::NAME && s.len() < 64 => {
            let mut out = s.as_bytes().to_vec();
            out.resize(64, 0);
            out
        }
        _ => return None,
    })
}

/// `NumericShort` or `NumericLong`: sign, display scale and weight, then the base-10000 digits.
fn numeric(n: &Numeric, out: &mut Vec<u8>) {
    let d = match n {
        Numeric::NaN => return out.extend_from_slice(&0xC000u16.to_le_bytes()),
        Numeric::PosInf => return out.extend_from_slice(&0xD000u16.to_le_bytes()),
        Numeric::NegInf => return out.extend_from_slice(&0xF000u16.to_le_bytes()),
        Numeric::Finite(d) => d,
    };
    let (groups, weight) = nbase_groups(d);
    let negative = d.sign() == num_bigint::Sign::Minus;
    let scale = n.dscale() as u16;
    if scale <= 63 && (-64..=63).contains(&weight) {
        let sign = if negative { 0x2000 } else { 0 };
        let below = if weight < 0 { 0x40 } else { 0 };
        out.extend_from_slice(&(0x8000 | sign | (scale << 7) | below | (weight as u16 & 0x3F)).to_le_bytes());
    } else {
        out.extend_from_slice(&((if negative { 0x4000 } else { 0 }) | (scale & 0x3FFF)).to_le_bytes());
        out.extend_from_slice(&(weight as i16).to_le_bytes());
    }
    groups.iter().for_each(|g| out.extend_from_slice(&g.to_le_bytes()));
}

const JB_SCALAR: u32 = 0x1000_0000;
const JB_OBJECT: u32 = 0x2000_0000;
const JB_ARRAY: u32 = 0x4000_0000;
const JENTRY_LENGTH: u32 = 0x0FFF_FFFF;
const JENTRY_NUMERIC: u32 = 0x1000_0000;
const JENTRY_FALSE: u32 = 0x2000_0000;
const JENTRY_TRUE: u32 = 0x3000_0000;
const JENTRY_NULL: u32 = 0x4000_0000;
const JENTRY_CONTAINER: u32 = 0x5000_0000;
const JENTRY_HAS_OFF: u32 = 0x8000_0000;
/// Every so many children an entry holds the offset of the child's end in place of its length.
const JB_OFFSET_STRIDE: usize = 32;

fn put_u32(out: &mut [u8], at: usize, value: u32) {
    if let Some(place) = out.get_mut(at..at + 4) {
        place.copy_from_slice(&value.to_le_bytes());
    }
}

fn jentry_len(n: usize) -> Option<u32> {
    u32::try_from(n).ok().filter(|&v| v < (1 << 28))
}

/// Appends `j` and returns the `JEntry` that describes it: its kind and length, padding included.
fn jsonb(j: &Jsonb, out: &mut Vec<u8>) -> Option<u32> {
    let start = out.len();
    Some(match j {
        Jsonb::Null => JENTRY_NULL,
        Jsonb::Bool(false) => JENTRY_FALSE,
        Jsonb::Bool(true) => JENTRY_TRUE,
        Jsonb::String(s) => {
            let len = jentry_len(s.len())?;
            out.extend_from_slice(s.as_bytes());
            len
        }
        Jsonb::Number(n) => {
            let header = align_up(start, 4);
            out.resize(header + 4, 0);
            numeric(n, out);
            let size = jentry_len(out.len() - header)?;
            put_u32(out, header, size << 2);
            JENTRY_NUMERIC | jentry_len(out.len() - start)?
        }
        Jsonb::Array(items) => {
            let count = jentry_len(items.len())?;
            let entries = container(JB_ARRAY | count, items.len(), out);
            let mut end = 0;
            for (i, item) in items.iter().enumerate() {
                let entry = jsonb(item, out)?;
                child(entry, i, &mut end, entries, out);
            }
            JENTRY_CONTAINER | jentry_len(out.len() - start)?
        }
        Jsonb::Object(pairs) => {
            let count = jentry_len(pairs.len())?;
            let entries = container(JB_OBJECT | count, 2 * pairs.len(), out);
            let mut end = 0;
            for (i, (key, _)) in pairs.iter().enumerate() {
                let key_len = jentry_len(key.len())?;
                out.extend_from_slice(key.as_bytes());
                child(key_len, i, &mut end, entries, out);
            }
            for (i, (_, value)) in pairs.iter().enumerate() {
                let entry = jsonb(value, out)?;
                child(entry, pairs.len() + i, &mut end, entries, out);
            }
            JENTRY_CONTAINER | jentry_len(out.len() - start)?
        }
    })
}

/// Starts a container: its header and room for `children` entries. Returns where the entries are.
fn container(header: u32, children: usize, out: &mut Vec<u8>) -> usize {
    out.resize(align_up(out.len(), 4), 0);
    out.extend_from_slice(&header.to_le_bytes());
    let entries = out.len();
    out.resize(entries + 4 * children, 0);
    entries
}

/// Stores the entry of child number `i`; `end` is where the children end so far.
fn child(entry: u32, i: usize, end: &mut u32, entries: usize, out: &mut [u8]) {
    *end += entry & JENTRY_LENGTH;
    let entry = if i.is_multiple_of(JB_OFFSET_STRIDE) { entry & !JENTRY_LENGTH | *end | JENTRY_HAS_OFF } else { entry };
    put_u32(out, entries + 4 * i, entry);
}

/// PostgreSQL's own compression with its default strategy (`pg_lzcompress.c`): input from 32 bytes, at
/// least 25 % saved, and a first match within 1 kB of output. `None` when it gives up.
pub fn pglz_compress(data: &[u8], always: bool) -> Option<Vec<u8>> {
    const HISTORY: usize = 4096;
    const MAX_OFFSET: usize = 0x0FFF;
    const MAX_MATCH: usize = 273;
    if data.len() < 32 && !always {
        return None;
    }
    let buckets = match data.len() {
        0..=127 => 512,
        128..=255 => 1024,
        256..=511 => 2048,
        512..=1023 => 4096,
        _ => 8192,
    };
    let hash = |p: usize| {
        let byte = |i: usize| usize::from(data[p + i]);
        let n = if data.len() - p >= 4 { (byte(0) << 6) ^ (byte(1) << 4) ^ (byte(2) << 2) ^ byte(3) } else { byte(0) };
        n & (buckets - 1)
    };
    // The positions with the same hash, newest first. Those out of reach of an offset are never followed.
    let mut heads: Vec<Option<usize>> = vec![None; buckets];
    let mut earlier: Vec<Option<usize>> = vec![None; HISTORY];
    // `PGLZ_strategy_always` asks for no saving and no early match, and loses interest more slowly.
    let limit = if always { data.len() } else { data.len().saturating_mul(3) / 4 };
    let (first_match_by, drop) = if always { (usize::MAX, 6) } else { (1024, 10) };
    let mut out: Vec<u8> = Vec::with_capacity(limit.min(1 << 20));
    // Each control byte tells for the 8 items after it which are matches.
    let (mut control, mut items) = (0, 0u32);
    let mut found_match = false;
    let mut at = 0;
    while at < data.len() {
        if out.len() >= limit || (!found_match && out.len() >= first_match_by) {
            return None;
        }
        let (mut best, mut offset, mut good_match) = (0, 0, 128);
        let mut candidate = heads[hash(at)];
        while let Some(p) = candidate {
            if at - p >= MAX_OFFSET {
                break;
            }
            let matched = data[at..].iter().zip(&data[p..]).take(MAX_MATCH).take_while(|(a, b)| a == b).count();
            if matched > best {
                (best, offset) = (matched, at - p);
            }
            candidate = earlier[p % HISTORY];
            if candidate.is_some() {
                if best >= good_match {
                    break;
                }
                good_match -= good_match * drop / 100;
            }
        }
        if items % 8 == 0 {
            control = out.len();
            out.push(0);
        }
        let length = if best > 2 {
            found_match = true;
            out[control] |= 1 << (items % 8);
            let high = (offset >> 4) as u8 & 0xF0;
            if best > 17 {
                out.extend_from_slice(&[high | 0x0F, offset as u8, (best - 18) as u8]);
            } else {
                out.extend_from_slice(&[high | (best - 3) as u8, offset as u8]);
            }
            best
        } else {
            out.push(data[at]);
            1
        };
        items += 1;
        for p in at..at + length {
            let h = hash(p);
            earlier[p % HISTORY] = heads[h];
            heads[h] = Some(p);
        }
        at += length;
    }
    (out.len() < limit).then_some(out)
}

/// PG `pglz_decompress`: at most `size` bytes. `None` for corrupt input, and with `complete` also when the
/// input does not give exactly `size` bytes.
pub fn pglz_decompress(data: &[u8], size: usize, complete: bool) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut at = 0;
    while at < data.len() && out.len() < size {
        let mut control = data[at];
        at += 1;
        for _ in 0..8 {
            if at >= data.len() || out.len() >= size {
                break;
            }
            if control & 1 != 0 {
                let (first, second) = (*data.get(at)?, *data.get(at + 1)?);
                at += 2;
                let mut length = usize::from(first & 0x0f) + 3;
                let offset = (usize::from(first & 0xf0) << 4) | usize::from(second);
                if length == 18 {
                    length += usize::from(*data.get(at)?);
                    at += 1;
                }
                if offset == 0 || offset > out.len() {
                    return None;
                }
                for _ in 0..length.min(size - out.len()) {
                    out.push(out[out.len() - offset]);
                }
            } else {
                out.push(data[at]);
                at += 1;
            }
            control >>= 1;
        }
    }
    (!complete || (out.len() == size && at == data.len())).then_some(out)
}

/// One block of the LZ4 format, as `LZ4_compress_default` writes it on a 64-bit platform.
fn lz4(data: &[u8]) -> Vec<u8> {
    const MIN_MATCH: usize = 4;
    const LAST_LITERALS: usize = 5;
    const MATCH_LIMIT: usize = 12;
    const MAX_DISTANCE: usize = 65535;
    let word = |p: usize| data.get(p..p + 4).and_then(|b| b.try_into().ok()).map_or(0, u32::from_le_bytes);
    // Short inputs use a table of 16-bit positions, which has twice as many entries.
    let short = data.len() < (64 << 10) + MATCH_LIMIT - 1;
    let hash = |p: usize| {
        if short {
            (word(p).wrapping_mul(2_654_435_761) >> 19) as usize
        } else {
            let five = u64::from(word(p)) | (u64::from(data.get(p + 4).copied().unwrap_or(0)) << 32);
            ((five << 24).wrapping_mul(889_523_592_379) >> 52) as usize
        }
    };
    let mut table = vec![0usize; if short { 8192 } else { 4096 }];
    let mut out = Vec::with_capacity(data.len() + data.len() / 255 + 16);
    let mut anchor = 0;
    if data.len() > MATCH_LIMIT {
        let search_end = data.len() - MATCH_LIMIT + 1;
        let match_end = data.len() - LAST_LITERALS;
        let near = |from: usize, at: usize| short || from + MAX_DISTANCE >= at;
        let mut at = 1;
        let mut next_hash = hash(at);
        'search: loop {
            // The longer nothing is found, the larger the steps.
            let (mut next, mut step, mut tries) = (at, 1, 64);
            let mut from;
            loop {
                let bucket = next_hash;
                at = next;
                from = table[bucket];
                next += step;
                step = tries >> 6;
                tries += 1;
                if next > search_end {
                    break 'search;
                }
                next_hash = hash(next);
                table[bucket] = at;
                if near(from, at) && word(from) == word(at) {
                    break;
                }
            }
            while at > anchor && from > 0 && data[at - 1] == data[from - 1] {
                at -= 1;
                from -= 1;
            }
            let mut token = lz4_literals(&data[anchor..at], &mut out);
            loop {
                out.extend_from_slice(&((at - from) as u16).to_le_bytes());
                let (rest, seen) = (&data[at + MIN_MATCH..match_end.max(at + MIN_MATCH)], &data[from + MIN_MATCH..]);
                let more = rest.iter().zip(seen).take_while(|(a, b)| a == b).count();
                out[token] |= more.min(15) as u8;
                if more >= 15 {
                    lz4_length(more - 15, &mut out);
                }
                at += more + MIN_MATCH;
                anchor = at;
                if at >= search_end {
                    break 'search;
                }
                table[hash(at - 2)] = at - 2;
                let bucket = hash(at);
                from = std::mem::replace(&mut table[bucket], at);
                if !near(from, at) || word(from) != word(at) {
                    break;
                }
                token = lz4_literals(&[], &mut out);
            }
            at += 1;
            next_hash = hash(at);
        }
    }
    lz4_literals(&data[anchor..], &mut out);
    out
}

/// Starts a sequence with its literals. Returns where its token is, which the match length completes.
fn lz4_literals(literals: &[u8], out: &mut Vec<u8>) -> usize {
    let token = out.len();
    out.push((literals.len().min(15) as u8) << 4);
    if literals.len() >= 15 {
        lz4_length(literals.len() - 15, out);
    }
    out.extend_from_slice(literals);
    token
}

fn lz4_length(rest: usize, out: &mut Vec<u8>) {
    out.resize(out.len() + rest / 255, 255);
    out.push((rest % 255) as u8);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::array::Array;
    use crate::json::parse::parse_jsonb;
    use crate::registry::builtin_env;
    use crate::tsearch::vector::{entry, Lexeme, TsVector};

    #[test]
    fn content_encodes_valid_array_tsvector_geo_and_jsonb() {
        let env = builtin_env();

        let int_arr = Array::from_vec(oids::INT4, vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)]);
        let bytes = content(env, &Datum::Array(Box::new(int_arr))).unwrap().unwrap();
        assert_eq!(&bytes[..4], &1i32.to_le_bytes());
        assert_eq!(&bytes[4..8], &32i32.to_le_bytes());
        assert_eq!(&bytes[8..12], &oids::INT4.to_le_bytes());
        assert_eq!(&bytes[12..16], &3i32.to_le_bytes());
        assert_eq!(&bytes[16..20], &1i32.to_le_bytes());
        assert_eq!(bytes[20], 0b101);
        assert_eq!(&bytes[28..32], &1i32.to_le_bytes());
        assert_eq!(&bytes[32..36], &3i32.to_le_bytes());

        let text_arr = Array::from_vec(oids::TEXT, vec![Datum::Text("hi".to_string())]);
        let bytes = content(env, &Datum::Array(Box::new(text_arr))).unwrap().unwrap();
        assert_eq!(&bytes[..4], &1i32.to_le_bytes());
        assert_eq!(&bytes[4..8], &0i32.to_le_bytes());
        assert_eq!(&bytes[20..24], &((6u32 << 2).to_le_bytes()));
        assert_eq!(&bytes[24..26], b"hi");

        let tsv = TsVector::from_lexemes(vec![Lexeme { word: "a".to_string(), positions: vec![entry(1, 0)] }]).unwrap();
        let bytes = content(env, &Datum::TsVector(Box::new(tsv))).unwrap().unwrap();
        assert_eq!(bytes, vec![1, 0, 0, 0, 3, 0, 0, 0, b'a', 0, 1, 0, 1, 0]);

        let path = Geo::Path { closed: true, points: vec![Point { x: 1.0, y: 2.0 }] };
        let bytes = content(env, &Datum::Geo(Box::new(path))).unwrap().unwrap();
        assert_eq!(&bytes[..4], &1i32.to_le_bytes());
        assert_eq!(&bytes[4..8], &1i32.to_le_bytes());
        assert_eq!(&bytes[8..12], &0i32.to_le_bytes());
        assert_eq!(&bytes[12..20], &1.0f64.to_le_bytes());
        assert_eq!(&bytes[20..28], &2.0f64.to_le_bytes());

        let poly = Geo::Polygon(vec![Point { x: 1.0, y: 2.0 }, Point { x: 3.0, y: 4.0 }]);
        let bytes = content(env, &Datum::Geo(Box::new(poly))).unwrap().unwrap();
        assert_eq!(bytes.len(), 68);
        assert_eq!(&bytes[..4], &2i32.to_le_bytes());
        assert_eq!(&bytes[4..12], &3.0f64.to_le_bytes());
        assert_eq!(&bytes[12..20], &4.0f64.to_le_bytes());
        assert_eq!(&bytes[20..28], &1.0f64.to_le_bytes());
        assert_eq!(&bytes[28..36], &2.0f64.to_le_bytes());

        let scalar = parse_jsonb("\"ok\"").unwrap();
        let bytes = content(env, &Datum::Jsonb(scalar)).unwrap().unwrap();
        assert_eq!(&bytes[..4], &(JB_ARRAY | JB_SCALAR | 1).to_le_bytes());
        assert_eq!(&bytes[4..8], &(JENTRY_HAS_OFF | 2).to_le_bytes());
        assert_eq!(&bytes[8..10], b"ok");

        let obj = parse_jsonb("{\"a\":1}").unwrap();
        let bytes = content(env, &Datum::Jsonb(obj)).unwrap().unwrap();
        assert_eq!(&bytes[..4], &(JB_OBJECT | 1).to_le_bytes());
        assert_eq!(&bytes[4..8], &(JENTRY_HAS_OFF | 1).to_le_bytes());
        assert_eq!(&bytes[12..13], b"a");

        let arr = parse_jsonb("[true]").unwrap();
        let bytes = content(env, &Datum::Jsonb(arr)).unwrap().unwrap();
        assert_eq!(&bytes[..4], &(JB_ARRAY | 1).to_le_bytes());
        assert_eq!(&bytes[4..8], &(JENTRY_HAS_OFF | JENTRY_TRUE).to_le_bytes());
    }

    #[test]
    fn oversized_tsvector_and_jentry_len_return_none() {
        let env = builtin_env();

        let long_word = TsVector::from_raw_for_test(vec![Lexeme { word: "a".repeat(2048), positions: Vec::new() }]);
        assert_eq!(content(env, &Datum::TsVector(Box::new(long_word))).unwrap(), None);

        let too_many_pos = TsVector::from_raw_for_test(vec![Lexeme { word: "a".to_string(), positions: vec![1; 65536] }]);
        assert_eq!(content(env, &Datum::TsVector(Box::new(too_many_pos))).unwrap(), None);

        assert_eq!(jentry_len((1 << 28) - 1), Some((1 << 28) - 1));
        assert_eq!(jentry_len(1 << 28), None);
    }
}
