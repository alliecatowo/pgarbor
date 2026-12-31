//! Pure validation, URL/digest, base64, and OCI manifest JSON helpers for `oci_store`.

use std::collections::BTreeMap;

use pgarbor_common::{PgError, Result, SqlState};

use crate::object_store::MANIFEST_KEY;
use crate::object_store_codec::validate_key;
use crate::s3_store::{parse_http_endpoint, reject_ctrl, reject_ctrl_or_space, ParsedEndpoint};

use super::{
    OciAuth, OCI_ARTIFACT_TYPE, OCI_EMPTY_CONFIG_MEDIA_TYPE, OCI_MANIFEST_LAYER_MEDIA_TYPE,
    OCI_MANIFEST_MEDIA_TYPE,
};

pub(super) const EMPTY_CONFIG_BYTES: &[u8] = b"{}";
pub(super) const OCI_TITLE_ANNOTATION: &str = "org.opencontainers.image.title";
const MAX_JSON_DEPTH: usize = 32;

pub(super) enum KeyTarget<'a> { Manifest, Blob(&'a str) }

pub(super) fn bad_param(msg: impl Into<String>) -> PgError { PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg) }
pub(super) fn io_status(msg: impl Into<String>) -> PgError { PgError::new(SqlState::IO_ERROR, msg) }

pub(super) fn parse_key_target(key: &str) -> Result<KeyTarget<'_>> {
    validate_key(key)?;
    if key == MANIFEST_KEY { return Ok(KeyTarget::Manifest); }
    if let Some(rest) = key.strip_prefix("objects/sha256/") {
        if let Some((pfx, hex)) = rest.split_once('/')
            && pfx.len() == 2 && is_lower_sha256_hex(hex) && &hex[..2] == pfx
        { return Ok(KeyTarget::Blob(hex)); }
        return Err(bad_param(format!("invalid OCI object digest key \"{key}\"")));
    }
    if let Some(rest) = key.strip_prefix("segments/")
        && let Some(stem) = rest.strip_suffix(".seg")
        && let Some((seq, hex)) = stem.split_once('-')
        && !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()) && is_lower_sha256_hex(hex)
    { return Ok(KeyTarget::Blob(hex)); }
    if let Some(hex) = key.strip_prefix("sha256:") && is_lower_sha256_hex(hex) {
        return Ok(KeyTarget::Blob(hex));
    }
    Err(bad_param(format!("unsupported OCI object store key \"{key}\"")))
}

fn is_lower_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_repo_segment(seg: &str) -> bool {
    // OCI Distribution spec: [a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*
    let b = seg.as_bytes();
    let is_alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let mut i = 0usize;
    if b.is_empty() || !is_alnum(b[0]) {
        return false;
    }
    while i < b.len() {
        while i < b.len() && is_alnum(b[i]) {
            i += 1;
        }
        if i == b.len() {
            return true;
        }
        match b[i] {
            b'.' => i += 1,
            b'_' => {
                i += 1;
                if i < b.len() && b[i] == b'_' {
                    i += 1;
                }
            }
            b'-' => {
                while i < b.len() && b[i] == b'-' {
                    i += 1;
                }
            }
            _ => return false,
        }
        if i == b.len() || !is_alnum(b[i]) {
            return false;
        }
    }
    true
}

pub(super) fn validate_repository(repo: &str) -> Result<()> {
    let ok = !repo.is_empty() && repo.len() <= 255 && !repo.starts_with('/') && !repo.ends_with('/')
        && repo.split('/').all(is_valid_repo_segment);
    if !ok { return Err(bad_param(format!("invalid OCI repository \"{repo}\""))); }
    Ok(())
}

pub(super) fn validate_tag(tag: &str) -> Result<()> {
    let mut bytes = tag.bytes();
    let ok = tag.len() <= 128
        && bytes.next().is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !ok { return Err(bad_param(format!("invalid OCI tag \"{tag}\""))); }
    Ok(())
}

pub(super) fn build_auth_header(auth: &OciAuth) -> Result<String> {
    match auth {
        OciAuth::Basic { username, password } => {
            reject_ctrl(username, "OCI username")?;
            reject_ctrl(password, "OCI password")?;
            if username.contains(':') { return Err(bad_param("OCI Basic auth username must not contain ':'")); }
            Ok(format!("Basic {}", base64_encode(format!("{username}:{password}").as_bytes())))
        }
        OciAuth::Bearer { token } => {
            if token.is_empty() { return Err(bad_param("OCI Bearer token must not be empty")); }
            reject_ctrl_or_space(token, "OCI Bearer token")?;
            Ok(format!("Bearer {token}"))
        }
    }
}

pub(super) fn has_encoded_traversal_or_sep(s: &str) -> bool {
    s.as_bytes().windows(3).any(|w| {
        w[0] == b'%'
            && matches!(
                (w[1].to_ascii_lowercase(), w[2].to_ascii_lowercase()),
                (b'2', b'e')
                    | (b'2', b'f')
                    | (b'5', b'c')
                    | (b'3', b'b')
                    | (b'2', b'5')
                    | (b'3', b'f')
                    | (b'2', b'3')
                    | (b'0', b'0')
                    | (b'0', b'a')
                    | (b'0', b'd')
            )
    })
}

pub(super) fn has_malformed_percent(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let valid = bytes.get(i + 1).copied().and_then(hex_nibble).is_some()
                && bytes.get(i + 2).copied().and_then(hex_nibble).is_some();
            if !valid {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_query_key(raw: &str) -> Result<Vec<u8>> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(hex_nibble),
                bytes.get(i + 2).copied().and_then(hex_nibble),
            ) else {
                return Err(io_status("invalid percent-encoding in OCI upload Location query key"));
            };
            let decoded = (hi << 4) | lo;
            if decoded == b'=' {
                return Err(io_status("OCI upload Location query key must not contain encoded '='"));
            }
            if decoded.is_ascii_control()
                || matches!(decoded, b'%' | b'&' | b';' | b'#' | b'+' | b' ')
            {
                return Err(io_status("OCI upload Location query key must not contain forbidden encoded character"));
            }
            out.push(decoded);
            i += 3;
        } else {
            if bytes[i] == b'+' {
                return Err(io_status("OCI upload Location query key must not contain '+'"));
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

pub(super) fn verify_response_digest(
    headers: &[(String, String)],
    expected_hex: &str,
    op: &str,
    require_present: bool,
) -> Result<()> {
    let expected = format!("sha256:{expected_hex}");
    let mut seen = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("docker-content-digest") {
            if v != &expected {
                return Err(PgError::corruption(format!(
                    "OCI {op} digest mismatch: expected {expected}, got {v}"
                )));
            }
            seen = true;
        }
    }
    if require_present && !seen {
        return Err(PgError::corruption(format!(
            "OCI {op} response missing Docker-Content-Digest header"
        )));
    }
    Ok(())
}

/// Parse an `http://` (default port 80) or `https://` (default port 443) OCI registry endpoint.
pub(super) fn parse_oci_endpoint(raw: &str) -> Result<ParsedEndpoint> {
    parse_http_endpoint(raw, "OCI")
}

/// Validate and resolve an OCI `POST 202` upload `Location` header.
/// Fails closed on cross-origin redirects (including scheme changes/downgrades between `http://`
/// and `https://`), scheme-relative `//` URLs, backslashes, `;` separators, percent-encoded
/// traversal/separators, fragments, path traversal, paths outside `uploads_prefix`, and `digest=`.
pub(super) fn resolve_upload_location(location: &str, ep: &ParsedEndpoint, uploads_prefix: &str, hex: &str) -> Result<String> {
    reject_ctrl_or_space(location, "OCI upload Location")?;
    if location.contains('#') { return Err(io_status("OCI upload Location must not contain fragment")); }
    if location.contains('\\') { return Err(io_status("OCI upload Location must not contain backslash")); }
    if location.contains(';') { return Err(io_status("OCI upload Location must not contain semicolon")); }
    if location.starts_with("//") { return Err(io_status("OCI upload Location must not be scheme-relative")); }
    let pq = if let Some((scheme, rest)) = location.get(..8)
        .filter(|p| p.eq_ignore_ascii_case("https://"))
        .map(|_| ("https", &location[8..]))
        .or_else(|| location.get(..7).filter(|p| p.eq_ignore_ascii_case("http://")).map(|_| ("http", &location[7..])))
    {
        let (authority, pq) = rest.find(['/', '?']).map_or((rest, "/"), |i| (&rest[..i], &rest[i..]));
        if authority.is_empty() { return Err(io_status("invalid OCI upload Location authority")); }
        let loc_ep = parse_oci_endpoint(&format!("{scheme}://{authority}"))?;
        if loc_ep.is_tls != ep.is_tls || !loc_ep.host.eq_ignore_ascii_case(&ep.host) || loc_ep.port != ep.port {
            return Err(io_status("OCI upload Location redirected to a different origin"));
        }
        pq
    } else if location.starts_with('/') { location }
    else { return Err(io_status("invalid OCI upload Location header")); };
    let (path, query) = pq.split_once('?').unwrap_or((pq, ""));
    if !path.starts_with(uploads_prefix)
        || path.contains("//")
        || has_encoded_traversal_or_sep(path)
        || has_malformed_percent(path)
        || path.split('/').any(|seg| seg == "." || seg == "..")
    {
        return Err(io_status("OCI upload Location path escapes repository uploads prefix"));
    }
    if !query.is_empty() {
        for kv in query.split('&') {
            let raw_key = kv.split_once('=').map_or(kv, |(k, _)| k);
            let key = decode_query_key(raw_key)?;
            if key.eq_ignore_ascii_case(b"digest") {
                return Err(io_status("OCI upload Location must not contain digest query parameter"));
            }
        }
    }
    let sep = if pq.contains('?') { '&' } else { '?' };
    Ok(format!("{pq}{sep}digest=sha256:{hex}"))
}

pub(super) fn encode_oci_manifest(empty_config_hex: &str, manifest_hex: &str, manifest_size: usize) -> String {
    format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{OCI_MANIFEST_MEDIA_TYPE}\",\
\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"config\":{{\"mediaType\":\"{OCI_EMPTY_CONFIG_MEDIA_TYPE}\",\"digest\":\"sha256:{empty_config_hex}\",\"size\":{}}},\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{manifest_hex}\",\"size\":{manifest_size},\
\"annotations\":{{\"{OCI_TITLE_ANNOTATION}\":\"{MANIFEST_KEY}\"}}}}]}}",
        EMPTY_CONFIG_BYTES.len()
    )
}

pub(super) fn parse_manifest_layer_descriptor(json: &str, max_bytes: usize) -> Result<(String, u64)> {
    let root = JsonParser::new(json).parse()?;
    let obj = root.as_object().ok_or_else(|| PgError::corruption("OCI manifest must be a JSON object"))?;
    let schema = obj.get("schemaVersion").and_then(JsonVal::as_u64);
    if schema != Some(2) { return Err(PgError::corruption(format!("unsupported OCI schemaVersion: {schema:?}"))); }
    let artifact_type = obj.get("artifactType").and_then(JsonVal::as_str);
    if artifact_type != Some(OCI_ARTIFACT_TYPE) {
        return Err(PgError::corruption(format!("unexpected OCI artifactType: {artifact_type:?}")));
    }
    let layers = obj.get("layers").and_then(JsonVal::as_array)
        .ok_or_else(|| PgError::corruption("OCI manifest missing layers array"))?;
    let mut matched: Option<(String, u64)> = None;
    for layer in layers {
        let Some(lo) = layer.as_object() else { continue };
        let title_ok = lo.get("annotations").and_then(JsonVal::as_object)
            .and_then(|a| a.get(OCI_TITLE_ANNOTATION)).and_then(JsonVal::as_str) == Some(MANIFEST_KEY);
        let mt_entry = lo.get("mediaType");
        let mt_ok = mt_entry.and_then(JsonVal::as_str) == Some(OCI_MANIFEST_LAYER_MEDIA_TYPE);
        if !(title_ok || mt_ok) { continue; }
        if !mt_ok {
            return Err(PgError::corruption("OCI manifest layer missing or unexpected mediaType"));
        }
        let digest = lo.get("digest").and_then(JsonVal::as_str)
            .ok_or_else(|| PgError::corruption("OCI manifest layer missing digest"))?;
        let hex = digest.strip_prefix("sha256:").filter(|h| is_lower_sha256_hex(h))
            .ok_or_else(|| PgError::corruption(format!("invalid OCI layer digest \"{digest}\"")))?;
        let size = lo.get("size").and_then(JsonVal::as_u64)
            .ok_or_else(|| PgError::corruption("OCI manifest layer missing size"))?;
        if size > max_bytes as u64 {
            return Err(PgError::corruption(format!("OCI manifest blob size {size} exceeds cap {max_bytes}")));
        }
        if matched.is_some() {
            return Err(PgError::corruption("OCI manifest contains multiple matching manifest.json layers"));
        }
        matched = Some((hex.to_string(), size));
    }
    matched.ok_or_else(|| PgError::corruption("OCI manifest missing PGArbor manifest.json layer"))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let (b0, b1, b2) = (chunk[0] as u32, chunk.get(1).copied().unwrap_or(0) as u32, chunk.get(2).copied().unwrap_or(0) as u32);
        let t = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((t >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((t >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((t >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(t & 0x3f) as usize] as char } else { '=' });
    }
    out
}

enum JsonVal { Null, Bool, Num(u64), Str(String), Arr(Vec<JsonVal>), Obj(BTreeMap<String, JsonVal>) }
impl JsonVal {
    fn as_u64(&self) -> Option<u64> { if let Self::Num(n) = self { Some(*n) } else { None } }
    fn as_str(&self) -> Option<&str> { if let Self::Str(s) = self { Some(s.as_str()) } else { None } }
    fn as_array(&self) -> Option<&[JsonVal]> { if let Self::Arr(a) = self { Some(a.as_slice()) } else { None } }
    fn as_object(&self) -> Option<&BTreeMap<String, JsonVal>> { if let Self::Obj(o) = self { Some(o) } else { None } }
}

struct JsonParser<'a> { src: &'a [u8], pos: usize }
impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self { Self { src: s.as_bytes(), pos: 0 } }
    fn peek(&self) -> Option<u8> { self.src.get(self.pos).copied() }
    fn skip_ws(&mut self) { while self.pos < self.src.len() && matches!(self.src[self.pos], b' ' | b'\t' | b'\r' | b'\n') { self.pos += 1; } }
    fn expect(&mut self, b: u8) -> Result<()> {
        if self.peek() == Some(b) { self.pos += 1; Ok(()) } else { Err(PgError::corruption("unexpected token in OCI manifest JSON")) }
    }
    fn parse(mut self) -> Result<JsonVal> {
        let val = self.parse_value(0)?;
        self.skip_ws();
        if self.pos != self.src.len() { return Err(PgError::corruption("trailing characters in OCI manifest JSON")); }
        Ok(val)
    }
    fn parse_value(&mut self, depth: usize) -> Result<JsonVal> {
        if depth > MAX_JSON_DEPTH { return Err(PgError::corruption("OCI manifest JSON nesting exceeds limit")); }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b't') => self.parse_lit(b"true", JsonVal::Bool),
            Some(b'f') => self.parse_lit(b"false", JsonVal::Bool),
            Some(b'n') => self.parse_lit(b"null", JsonVal::Null),
            Some(b'0'..=b'9') => self.parse_u64().map(JsonVal::Num),
            _ => Err(PgError::corruption("invalid value in OCI manifest JSON")),
        }
    }
    fn parse_lit(&mut self, lit: &[u8], out: JsonVal) -> Result<JsonVal> {
        if self.src.get(self.pos..self.pos + lit.len()) == Some(lit) { self.pos += lit.len(); Ok(out) }
        else { Err(PgError::corruption("invalid literal in OCI manifest JSON")) }
    }
    fn parse_u64(&mut self) -> Result<u64> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) { self.pos += 1; }
        let s = std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| PgError::corruption("invalid number in OCI JSON"))?;
        if s.len() > 1 && s.starts_with('0') {
            return Err(PgError::corruption("leading zero in OCI manifest JSON number"));
        }
        s.parse::<u64>().map_err(|_| PgError::corruption("number overflow in OCI JSON"))
    }
    fn parse_object(&mut self, depth: usize) -> Result<JsonVal> {
        self.expect(b'{')?;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') { self.pos += 1; return Ok(JsonVal::Obj(map)); }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect(b':')?;
            if map.insert(key, self.parse_value(depth)?).is_some() {
                return Err(PgError::corruption("duplicate key in OCI manifest JSON"));
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => { self.pos += 1; return Ok(JsonVal::Obj(map)); }
                _ => return Err(PgError::corruption("expected ',' or '}' in OCI manifest JSON")),
            }
        }
    }
    fn parse_array(&mut self, depth: usize) -> Result<JsonVal> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') { self.pos += 1; return Ok(JsonVal::Arr(items)); }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => { self.pos += 1; return Ok(JsonVal::Arr(items)); }
                _ => return Err(PgError::corruption("expected ',' or ']' in OCI manifest JSON")),
            }
        }
    }
    fn parse_hex4(&mut self) -> Result<u16> {
        let slice = self.src.get(self.pos..self.pos + 4).ok_or_else(|| PgError::corruption("truncated \\u escape in OCI JSON"))?;
        self.pos += 4;
        let s = std::str::from_utf8(slice).map_err(|_| PgError::corruption("bad \\u escape in OCI JSON"))?;
        u16::from_str_radix(s, 16).map_err(|_| PgError::corruption("bad \\u escape in OCI JSON"))
    }
    fn parse_string(&mut self) -> Result<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.peek().ok_or_else(|| PgError::corruption("truncated escape in OCI JSON"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'), b'\\' => out.push('\\'), b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'), b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'), b'r' => out.push('\r'), b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.parse_hex4()?;
                            let ch = if (0xD800..=0xDBFF).contains(&hi) {
                                self.expect(b'\\')?; self.expect(b'u')?;
                                let lo = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&lo) { return Err(PgError::corruption("invalid surrogate pair in OCI JSON")); }
                                char::from_u32(0x10000 + (((hi - 0xD800) as u32) << 10) + ((lo - 0xDC00) as u32))
                                    .ok_or_else(|| PgError::corruption("invalid code point"))?
                            } else {
                                char::from_u32(hi as u32).ok_or_else(|| PgError::corruption("lone surrogate in OCI JSON"))?
                            };
                            out.push(ch);
                        }
                        _ => return Err(PgError::corruption("invalid escape in OCI manifest JSON")),
                    }
                }
                0x00..=0x1f => return Err(PgError::corruption("unescaped control char in OCI JSON string")),
                0x20..=0x7f => out.push(b as char),
                _ => {
                    let start = self.pos - 1;
                    while self.pos < self.src.len() && self.src[self.pos] >= 0x80 { self.pos += 1; }
                    let s = std::str::from_utf8(&self.src[start..self.pos])
                        .map_err(|_| PgError::corruption("invalid UTF-8 in OCI manifest JSON string"))?;
                    out.push_str(s);
                }
            }
        }
        Err(PgError::corruption("unterminated string in OCI manifest JSON"))
    }
}
