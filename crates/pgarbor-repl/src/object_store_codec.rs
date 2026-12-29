//! Binary `.seg` segment and zero-dependency `manifest.json` codecs for [`crate::object_store`].
use std::collections::BTreeMap;

use pgarbor_common::{DatabaseUuid, PgError, Result, SqlState};
use pgarbor_storage::format::consts::{is_valid_page_size, FEATURE_ENCRYPTED_PAGES, SUPERBLOCK_SLOT_SIZE};
use pgarbor_storage::format::superblock::{SlotStatus, Superblock};
use sha2::{Digest, Sha256};

use crate::hex16;
use crate::object_store::{encrypted_err, ObjStoreManifest, SegmentKind, SegmentMeta, MANIFEST_VERSION};
use crate::protocol::{read_arr, read_u32_le, read_u64_le};

/// 8-byte magic header identifying an immutable object-store segment file.
pub const SEGMENT_MAGIC: [u8; 8] = *b"PGAOSEG\x01";
/// Supported segment binary format version.
pub const SEGMENT_VERSION: u32 = 1;
const SEG_HEADER_LEN: usize = 84;
const SEG_TRAILER_LEN: usize = 32;

pub(crate) struct SegmentHeader {
    pub kind: SegmentKind,
    pub page_size: u32,
    pub commit_seq: u64,
    pub base_commit_seq: u64,
    pub from_page_count: u64,
    pub to_page_count: u64,
    pub page_generation: u64,
    pub db_uuid: [u8; 16],
}

pub(crate) struct DecodedSegment {
    pub superblock: Superblock,
    pub entries: Vec<(u64, [u8; 32])>,
}

pub(crate) fn validate_key(key: &str) -> Result<()> {
    let bad = key.is_empty()
        || key.starts_with('/')
        || key.ends_with('/')
        || key.chars().any(|c| c.is_control() || matches!(c, '\\' | '\0' | '"'))
        || key.split('/').any(|p| p.is_empty() || p == "." || p == "..");
    if bad {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid object store key \"{key}\"")));
    }
    Ok(())
}

pub(crate) fn object_key(digest: &[u8; 32]) -> String {
    let hex = hex32(digest);
    format!("objects/sha256/{}/{hex}", &hex[..2])
}

pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub(crate) fn hex32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    bytes.iter().flat_map(|&b| [HEX[(b >> 4) as usize] as char, HEX[(b & 0x0f) as usize] as char]).collect()
}

fn decode_hex_arr<const N: usize>(s: &str, label: &str) -> Result<[u8; N]> {
    if s.len() != N * 2 {
        return Err(PgError::corruption(format!("invalid hex length for {label}")));
    }
    let nib = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; N];
    let raw = s.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = (nib(raw[i * 2]).ok_or_else(|| PgError::corruption("bad hex"))? << 4)
            | nib(raw[i * 2 + 1]).ok_or_else(|| PgError::corruption("bad hex"))?;
    }
    Ok(out)
}

pub(crate) fn encode_segment(hdr: &SegmentHeader, sb_slot: &[u8], entries: &[(u64, [u8; 32])]) -> Result<Vec<u8>> {
    if sb_slot.len() != SUPERBLOCK_SLOT_SIZE {
        return Err(PgError::internal("superblock slot must be 4096 bytes"));
    }
    let mut out = Vec::with_capacity(SEG_HEADER_LEN + SUPERBLOCK_SLOT_SIZE + entries.len() * 40 + SEG_TRAILER_LEN);
    out.extend_from_slice(&SEGMENT_MAGIC);
    out.extend_from_slice(&SEGMENT_VERSION.to_le_bytes());
    out.extend_from_slice(&[hdr.kind as u8, 0, 0, 0]);
    out.extend_from_slice(&hdr.page_size.to_le_bytes());
    for v in [hdr.commit_seq, hdr.base_commit_seq, hdr.from_page_count, hdr.to_page_count, hdr.page_generation] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&hdr.db_uuid);
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    debug_assert_eq!(out.len(), SEG_HEADER_LEN);
    out.extend_from_slice(sb_slot);
    for (page_id, digest) in entries {
        out.extend_from_slice(&page_id.to_le_bytes());
        out.extend_from_slice(digest);
    }
    out.extend_from_slice(&sha256_bytes(&out));
    Ok(out)
}

pub(crate) fn decode_segment(bytes: &[u8], meta: &SegmentMeta, manifest: &ObjStoreManifest) -> Result<DecodedSegment> {
    if bytes.len() < SEG_HEADER_LEN + SUPERBLOCK_SLOT_SIZE + SEG_TRAILER_LEN {
        return Err(PgError::corruption(format!("segment \"{}\" is truncated", meta.key)));
    }
    let (body, trailer) = bytes.split_at(bytes.len() - SEG_TRAILER_LEN);
    if sha256_bytes(body) != trailer {
        return Err(PgError::corruption(format!("segment \"{}\" trailer SHA-256 mismatch", meta.key)));
    }
    let mut pos = 0usize;
    let magic = read_arr::<8>(body, &mut pos)?;
    let version = read_u32_le(body, &mut pos)?;
    let flags = read_arr::<4>(body, &mut pos)?;
    if magic != SEGMENT_MAGIC || version != SEGMENT_VERSION {
        return Err(PgError::corruption("bad segment magic or version"));
    }
    let kind = SegmentKind::from_u8(flags[0]).ok_or_else(|| PgError::corruption("unknown segment kind"))?;
    let page_size = read_u32_le(body, &mut pos)?;
    let commit_seq = read_u64_le(body, &mut pos)?;
    let base_commit_seq = read_u64_le(body, &mut pos)?;
    let from_page_count = read_u64_le(body, &mut pos)?;
    let to_page_count = read_u64_le(body, &mut pos)?;
    let page_generation = read_u64_le(body, &mut pos)?;
    let db_uuid = read_arr::<16>(body, &mut pos)?;
    let entry_count = read_u64_le(body, &mut pos)?;
    if kind != meta.kind
        || page_size != manifest.page_size
        || !is_valid_page_size(page_size)
        || commit_seq != meta.commit_seq
        || base_commit_seq != meta.base_commit_seq
        || from_page_count != meta.from_page_count
        || to_page_count != meta.to_page_count
        || page_generation != meta.page_generation
        || db_uuid != manifest.db_uuid
        || entry_count != meta.page_count_stored
    {
        return Err(PgError::corruption("segment header disagrees with manifest"));
    }
    let entries_off = SEG_HEADER_LEN + SUPERBLOCK_SLOT_SIZE;
    let entry_bytes = usize::try_from(entry_count)
        .ok()
        .and_then(|n| n.checked_mul(40))
        .ok_or_else(|| PgError::corruption("segment entry overflow"))?;
    if body.len() != entries_off + entry_bytes {
        return Err(PgError::corruption("segment entry table length mismatch"));
    }
    let SlotStatus::Valid(superblock) = Superblock::decode(&body[SEG_HEADER_LEN..entries_off])? else {
        return Err(PgError::corruption("segment contains invalid superblock"));
    };
    if superblock.db_uuid != DatabaseUuid(db_uuid)
        || superblock.page_size != page_size
        || superblock.commit_seq.0 != commit_seq
        || superblock.page_count != to_page_count
    {
        return Err(PgError::corruption("segment superblock disagrees with header"));
    }
    if (superblock.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return Err(encrypted_err());
    }
    if entry_count > to_page_count.saturating_sub(from_page_count) {
        return Err(PgError::corruption("segment entry count exceeds page range"));
    }
    let mut entries = Vec::with_capacity(entry_count as usize);
    let mut seen_pages = std::collections::HashSet::with_capacity(entry_count as usize);
    let mut epos = entries_off;
    for _ in 0..entry_count {
        let page_id = read_u64_le(body, &mut epos)?;
        if page_id <= from_page_count || page_id > to_page_count {
            return Err(PgError::corruption(format!(
                "segment page id {page_id} outside ({from_page_count}, {to_page_count}]"
            )));
        }
        if !seen_pages.insert(page_id) {
            return Err(PgError::corruption(format!("duplicate segment page id {page_id}")));
        }
        entries.push((page_id, read_arr::<32>(body, &mut epos)?));
    }
    Ok(DecodedSegment { superblock, entries })
}

// ---------------------------------------------------------------------------------------------
// Zero-dependency strict manifest JSON codec
// ---------------------------------------------------------------------------------------------

pub(crate) fn encode_manifest_json(m: &ObjStoreManifest) -> String {
    let segs: Vec<String> = m
        .segments
        .iter()
        .map(|s| {
            format!(
                "    {{\"commit_seq\":{},\"base_commit_seq\":{},\"kind\":\"{}\",\"from_page_count\":{},\"to_page_count\":{},\"page_generation\":{},\"page_count_stored\":{},\"key\":\"{}\",\"sha256\":\"{}\"}}",
                s.commit_seq, s.base_commit_seq, s.kind.as_str(), s.from_page_count, s.to_page_count,
                s.page_generation, s.page_count_stored, s.key.replace('\\', "\\\\").replace('"', "\\\""), s.sha256
            )
        })
        .collect();
    format!(
        "{{\n  \"version\":{},\n  \"db_uuid\":\"{}\",\n  \"page_size\":{},\n  \"page_generation\":{},\n  \"latest_commit_seq\":{},\n  \"segments\":[\n{}\n  ]\n}}\n",
        m.version, hex16(&m.db_uuid), m.page_size, m.page_generation, m.latest_commit_seq, segs.join(",\n")
    )
}

struct JsonCur<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> JsonCur<'a> {
    fn ws(&mut self) {
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.src.get(self.pos).copied()
    }
    fn eat(&mut self, b: u8) -> Result<()> {
        if self.peek() != Some(b) {
            return Err(PgError::corruption(format!("manifest JSON expected '{}'", b as char)));
        }
        self.pos += 1;
        Ok(())
    }
    fn parse_str(&mut self) -> Result<String> {
        self.eat(b'"')?;
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => match self.src.get(self.pos).copied() {
                    Some(c @ (b'"' | b'\\' | b'/')) => {
                        self.pos += 1;
                        out.push(c as char);
                    }
                    _ => return Err(PgError::corruption("unsupported manifest JSON escape")),
                },
                c if c < 0x20 => return Err(PgError::corruption("unescaped control char in manifest JSON string")),
                c if c < 0x80 => out.push(c as char),
                _ => {
                    let start = self.pos - 1;
                    while self.pos < self.src.len() && self.src[self.pos] >= 0x80 {
                        self.pos += 1;
                    }
                    out.push_str(std::str::from_utf8(&self.src[start..self.pos])
                        .map_err(|_| PgError::corruption("invalid UTF-8 in manifest JSON string"))?);
                }
            }
        }
        Err(PgError::corruption("unterminated manifest JSON string"))
    }
    fn parse_scalar(&mut self) -> Result<String> {
        if self.peek() == Some(b'"') {
            return self.parse_str();
        }
        let start = self.pos;
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(PgError::corruption("expected manifest JSON value"));
        }
        Ok(std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| PgError::corruption("bad number"))?.into())
    }
    fn parse_obj(&mut self, depth: usize) -> Result<(BTreeMap<String, String>, Option<Vec<BTreeMap<String, String>>>)> {
        self.eat(b'{')?;
        let (mut scalars, mut segs) = (BTreeMap::new(), None);
        if self.peek() != Some(b'}') {
            loop {
                let k = self.parse_str()?;
                self.eat(b':')?;
                if k == "segments" {
                    if depth > 0 {
                        return Err(PgError::corruption("nested \"segments\" field in manifest JSON"));
                    }
                    if segs.is_some() {
                        return Err(PgError::corruption("duplicate \"segments\" field in manifest JSON"));
                    }
                    self.eat(b'[')?;
                    let mut list = Vec::new();
                    if self.peek() != Some(b']') {
                        loop {
                            list.push(self.parse_obj(depth + 1)?.0);
                            if self.peek() == Some(b',') { self.pos += 1; } else { break; }
                        }
                    }
                    self.eat(b']')?;
                    segs = Some(list);
                } else if scalars.insert(k, self.parse_scalar()?).is_some() {
                    return Err(PgError::corruption("duplicate manifest JSON field"));
                }
                if self.peek() == Some(b',') { self.pos += 1; } else { break; }
            }
        }
        self.eat(b'}')?;
        Ok((scalars, segs))
    }
}

fn req_u64(m: &BTreeMap<String, String>, k: &str) -> Result<u64> {
    m.get(k)
        .ok_or_else(|| PgError::corruption(format!("manifest missing \"{k}\"")))?
        .parse::<u64>()
        .map_err(|_| PgError::corruption(format!("manifest bad integer \"{k}\"")))
}

fn req_str<'a>(m: &'a BTreeMap<String, String>, k: &str) -> Result<&'a str> {
    m.get(k).map(String::as_str).ok_or_else(|| PgError::corruption(format!("manifest missing \"{k}\"")))
}

pub(crate) fn decode_manifest_json(text: &str) -> Result<ObjStoreManifest> {
    let mut cur = JsonCur { src: text.as_bytes(), pos: 0 };
    let (root, raw_segs) = cur.parse_obj(0)?;
    if cur.peek().is_some() {
        return Err(PgError::corruption("trailing bytes in manifest JSON"));
    }
    let version = u32::try_from(req_u64(&root, "version")?)
        .map_err(|_| PgError::corruption("manifest version overflow"))?;
    let page_size = u32::try_from(req_u64(&root, "page_size")?)
        .map_err(|_| PgError::corruption("manifest page_size overflow"))?;
    if version != MANIFEST_VERSION || !is_valid_page_size(page_size) {
        return Err(PgError::corruption("unsupported manifest version or page_size"));
    }
    let mut segments = Vec::new();
    for s in raw_segs.ok_or_else(|| PgError::corruption("manifest missing \"segments\""))? {
        let key = req_str(&s, "key")?.to_string();
        validate_key(&key)?;
        let sha256 = req_str(&s, "sha256")?.to_string();
        let _ = decode_hex_arr::<32>(&sha256, "segment sha256")?;
        segments.push(SegmentMeta {
            commit_seq: req_u64(&s, "commit_seq")?,
            base_commit_seq: req_u64(&s, "base_commit_seq")?,
            kind: SegmentKind::from_str(req_str(&s, "kind")?)
                .ok_or_else(|| PgError::corruption("unknown segment kind"))?,
            from_page_count: req_u64(&s, "from_page_count")?,
            to_page_count: req_u64(&s, "to_page_count")?,
            page_generation: req_u64(&s, "page_generation")?,
            page_count_stored: req_u64(&s, "page_count_stored")?,
            key,
            sha256,
        });
    }
    Ok(ObjStoreManifest {
        version,
        db_uuid: decode_hex_arr::<16>(req_str(&root, "db_uuid")?, "db_uuid")?,
        page_size,
        page_generation: req_u64(&root, "page_generation")?,
        latest_commit_seq: req_u64(&root, "latest_commit_seq")?,
        segments,
    })
}
