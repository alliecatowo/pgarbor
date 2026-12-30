//! Deterministic SQL literal and PII redaction for Time-Capsule recordings.

pub(super) const MAX_REDACT_DEPTH: usize = 8;

struct KvFrame { depth: usize, arg_idx: usize, key_is_secret: bool }

/// Deterministically redact PII inside SQL string literals while preserving SQL structure.
/// Masks secret/password/token literals (`[REDACTED_SECRET]`), emails (`[REDACTED_EMAIL]`),
/// SSNs (`[REDACTED_SSN]`), and credit-card-like digit runs (`[REDACTED_CC]`).
pub fn redact_sql_literals(sql: &str) -> String { redact_sql_inner(sql).0 }

pub(super) fn redact_sql_inner(sql: &str) -> (String, Vec<usize>) { redact_sql_depth(sql, 0) }

fn skip_block_comment(bytes: &[u8], mut i: usize) -> usize {
    i += 2; let mut d = 1usize;
    while i < bytes.len() && d > 0 {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') { d += 1; i += 2; }
        else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') { d -= 1; i += 2; }
        else { i += 1; }
    }
    i
}

fn sql_mentions_secret(s: &str) -> bool {
    let mut start = None::<usize>;
    for (idx, b) in s.bytes().enumerate() {
        if is_ident_char(b) {
            if start.is_none() { start = Some(idx); }
        } else if let Some(st) = start.take() && is_secret_key(&s[st..idx].to_ascii_lowercase()) {
            return true;
        }
    }
    start.is_some_and(|st| is_secret_key(&s[st..].to_ascii_lowercase()))
}

fn push_exec_tail(tail: &mut String, piece: &str) {
    for ch in piece.chars() {
        tail.push(ch.to_ascii_lowercase());
    }
    if tail.len() > 64 {
        let mut cut = tail.len() - 64;
        while !tail.is_char_boundary(cut) { cut += 1; }
        tail.drain(0..cut);
    }
}

#[path = "capsule_redact_sql.rs"]
mod redact_sql;

pub(super) fn redact_sql_depth(sql: &str, depth: usize) -> (String, Vec<usize>) {
    if depth >= MAX_REDACT_DEPTH { return ("[REDACTED_SECRET]".into(), Vec::new()); }
    let bytes = sql.as_bytes();
    let mut st = redact_sql::RedactState::new(sql.len(), depth);
    while st.i < bytes.len() {
        let b = bytes[st.i];
        let active = st.is_active();
        if b == b'-' && bytes.get(st.i + 1) == Some(&b'-') {
            let s = st.i;
            while st.i < bytes.len() && bytes[st.i] != b'\n' { st.i += 1; }
            st.out.push_str(&sql[s..st.i]);
        } else if b == b'/' && bytes.get(st.i + 1) == Some(&b'*') {
            let s = st.i;
            st.i = skip_block_comment(bytes, st.i);
            st.out.push_str(&sql[s..st.i]);
        } else if (b == b'-' || b == b'#') && bytes.get(st.i + 1) == Some(&b'>') {
            let n = if bytes.get(st.i + 2) == Some(&b'>') { 3 } else { 2 };
            st.out.push_str(&sql[st.i..st.i + n]);
            st.i += n;
            st.saw_json_arrow = true;
            st.clear_last_ident();
        } else if ((b == b'U' || b == b'u') && bytes.get(st.i + 1) == Some(&b'&') && bytes.get(st.i + 2) == Some(&b'"') && (st.i == 0 || !is_ident_char(bytes[st.i - 1]))) || b == b'"' {
            st.scan_quoted_ident(sql, bytes);
        } else if ((b == b'U' || b == b'u') && bytes.get(st.i + 1) == Some(&b'&') && bytes.get(st.i + 2) == Some(&b'\'')
                    && (st.i == 0 || !is_ident_char(bytes[st.i - 1])))
               || ((b == b'E' || b == b'e') && bytes.get(st.i + 1) == Some(&b'\'') && (st.i == 0 || !is_ident_char(bytes[st.i - 1])))
               || b == b'\''
        {
            st.scan_single_quoted(sql, bytes, active);
        } else if b == b'$' {
            if st.scan_dollar(sql, bytes, active) { break; }
        } else if is_ident_start(b) {
            st.scan_ident(sql, bytes, active);
        } else if st.scan_punct(sql, bytes, active) {
            break;
        }
    }
    (st.out, st.secret_params)
}

fn is_exec_dyn_fn(lower: &str) -> bool {
    matches!(
        lower,
        "format"
            | "concat"
            | "concat_ws"
            | "quote_literal"
            | "quote_nullable"
            | "replace"
            | "translate"
            | "overlay"
            | "regexp_replace"
            | "chr"
            | "convert_from"
            | "decode"
            | "lpad"
            | "rpad"
            | "repeat"
            | "substr"
            | "substring"
            | "left"
            | "right"
            | "btrim"
            | "trim"
            | "lower"
            | "upper"
            | "array_to_string"
            | "string_agg"
    )
}

fn dispatch_fn_ident(lower: &str, set_cfg: &mut bool, kv_fn: &mut bool, wrap_fn: &mut bool) {
    match lower {
        "set_config" => *set_cfg = true,
        "json_build_object" | "jsonb_build_object" | "hstore" => *kv_fn = true,
        _ if is_wrap_skip_fn(lower) => *wrap_fn = true,
        _ => {}
    }
}

fn is_secret_json_key(s: &str) -> bool {
    s.trim_matches(['{', '}']).split(',').any(|p| is_secret_key(p.trim().trim_matches('"')))
}

fn is_wrap_skip_fn(lower: &str) -> bool {
    matches!(
        lower,
        "lower" | "upper" | "trim" | "btrim" | "ltrim" | "rtrim" | "md5" | "sha224" | "sha256"
            | "sha384" | "sha512" | "coalesce" | "nullif" | "cast" | "pgp_sym_encrypt"
            | "pgp_sym_decrypt" | "pgp_pub_encrypt" | "pgp_pub_decrypt" | "crypt" | "gen_salt"
            | "concat" | "concat_ws" | "encode" | "decode" | "convert_to" | "convert_from"
            | "digest" | "encrypt" | "decrypt" | "substr" | "substring" | "left" | "right"
            | "replace" | "format"
    )
}

fn is_skip_ident(lower: &str) -> bool {
    matches!(lower, "like" | "ilike" | "not" | "is" | "by" | "to" | "with" | "set") || is_wrap_skip_fn(lower)
}

fn emit_pii_or_raw(out: &mut String, raw: &str, decoded: Option<&str>, is_esc: bool) {
    if let Some(dec) = decoded {
        let red = redact_pii_text(dec);
        if red != dec {
            if is_esc { out.push_str(&escape_e_str(&red)); } else { out.push_str(&red.replace('\'', "''")); }
        } else { out.push_str(raw); }
    } else { out.push_str(&redact_pii_text(raw)); }
}

fn parse_uescape(sql: &str, start: usize) -> Option<(usize, char)> {
    let bytes = sql.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
    if !bytes.get(i..i + 7).is_some_and(|s| s.eq_ignore_ascii_case(b"uescape")) { return None; }
    i += 7;
    if bytes.get(i).is_some_and(|&c| is_ident_char(c)) { return None; }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
    if bytes.get(i) != Some(&b'\'') { return None; }
    i += 1;
    let ch = sql[i..].chars().next()?;
    i += ch.len_utf8();
    if bytes.get(i) != Some(&b'\'') { return None; }
    Some((i + 1, ch))
}

pub(super) fn decode_pg_unicode_escapes(s: &str, esc: char) -> String {
    let chars: Vec<char> = s.chars().collect();
    let (mut out, mut i) = (String::with_capacity(s.len()), 0usize);
    let hex_n = |start: usize, n: usize| -> Option<u32> {
        let sl = chars.get(start..start + n)?;
        if !sl.iter().all(char::is_ascii_hexdigit) { return None; }
        let slice: String = sl.iter().collect();
        u32::from_str_radix(&slice, 16).ok()
    };
    while i < chars.len() {
        if chars[i] == esc {
            if chars.get(i + 1) == Some(&esc) { out.push(esc); i += 2; continue; }
            if chars.get(i + 1) == Some(&'+') && let Some(code) = hex_n(i + 2, 6).and_then(char::from_u32) {
                out.push(code); i += 8; continue;
            }
            if let Some(u1) = hex_n(i + 1, 4) {
                if (0xD800..=0xDBFF).contains(&u1) && chars.get(i + 5) == Some(&esc)
                    && let Some(u2) = hex_n(i + 6, 4).filter(|v| (0xDC00..=0xDFFF).contains(v))
                    && let Some(ch) = char::from_u32(0x10000 + ((u1 - 0xD800) << 10) + (u2 - 0xDC00))
                { out.push(ch); i += 10; continue; }
                if let Some(ch) = char::from_u32(u1) { out.push(ch); i += 5; continue; }
            }
        }
        out.push(chars[i]); i += 1;
    }
    out
}

pub(super) fn unescape_e_str(s: &str) -> String {
    let bytes = s.as_bytes();
    let (mut out, mut raw, mut i) = (String::with_capacity(s.len()), Vec::<u8>::new(), 0usize);
    let flush = |o: &mut String, r: &mut Vec<u8>| { if !r.is_empty() { o.push_str(&String::from_utf8_lossy(r)); r.clear(); } };
    let hex_n = |p: usize, n: usize| -> Option<u32> {
        let sl = bytes.get(p..p + n)?;
        if !sl.iter().all(u8::is_ascii_hexdigit) { return None; }
        u32::from_str_radix(std::str::from_utf8(sl).ok()?, 16).ok()
    };
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'b' | b'f' | b'n' | b'r' | b't' => {
                    flush(&mut out, &mut raw);
                    out.push(match bytes[i] { b'b' => '\u{08}', b'f' => '\u{0C}', b'n' => '\n', b'r' => '\r', _ => '\t' });
                    i += 1;
                }
                b'x' => {
                    i += 1; let (mut v, mut n) = (0u8, 0);
                    while n < 2 && let Some(&d) = bytes.get(i).filter(|b| b.is_ascii_hexdigit()) {
                        v = (v << 4) | (d as char).to_digit(16).unwrap_or(0) as u8; i += 1; n += 1;
                    }
                    if n > 0 { raw.push(v); } else { flush(&mut out, &mut raw); out.push('x'); }
                }
                b'0'..=b'7' => {
                    let (mut v, mut n) = (0u32, 0);
                    while n < 3 && let Some(&d) = bytes.get(i).filter(|b| (b'0'..=b'7').contains(b)) {
                        v = (v << 3) | u32::from(d - b'0'); i += 1; n += 1;
                    }
                    raw.push((v & 0xff) as u8);
                }
                b'u' => {
                    flush(&mut out, &mut raw);
                    if let Some(u1) = hex_n(i + 1, 4) {
                        if (0xD800..=0xDBFF).contains(&u1) && bytes.get(i + 5..i + 7) == Some(b"\\u")
                            && let Some(u2) = hex_n(i + 7, 4).filter(|v| (0xDC00..=0xDFFF).contains(v))
                            && let Some(ch) = char::from_u32(0x10000 + ((u1 - 0xD800) << 10) + (u2 - 0xDC00))
                        { out.push(ch); i += 11; continue; }
                        if let Some(ch) = char::from_u32(u1) { out.push(ch); i += 5; continue; }
                    }
                    out.push('u'); i += 1;
                }
                b'U' => {
                    flush(&mut out, &mut raw);
                    if let Some(ch) = hex_n(i + 1, 8).and_then(char::from_u32) { out.push(ch); i += 9; continue; }
                    out.push('U'); i += 1;
                }
                _ => { flush(&mut out, &mut raw); if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } }
            }
        } else if bytes[i] == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
            flush(&mut out, &mut raw); out.push('\''); i += 2;
        } else {
            flush(&mut out, &mut raw);
            if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
        }
    }
    flush(&mut out, &mut raw); out
}

fn escape_e_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"), '\'' => out.push_str("\\'"), '\u{08}' => out.push_str("\\b"), '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"), '\r' => out.push_str("\\r"), '\t' => out.push_str("\\t"), o => out.push(o),
        }
    }
    out
}

/// Scrub emails, SSNs, and credit-card-like digit runs from a plain text value.
pub fn redact_pii_text(input: &str) -> String { redact_credit_cards(&redact_ssns(&redact_emails(input))) }

fn is_ident_start(b: u8) -> bool { b.is_ascii_alphabetic() || b == b'_' }
fn is_ident_char(b: u8) -> bool { b.is_ascii_alphanumeric() || b == b'_' }

fn is_secret_key(ident: &str) -> bool {
    matches!(
        ident,
        "password" | "passwd" | "pwd" | "passphrase" | "secret" | "token" | "apikey" | "api_key"
            | "access_key" | "access_token" | "refresh_token" | "session_token" | "secret_key"
            | "private_key" | "auth_token" | "client_secret" | "bearer" | "authorization" | "auth"
            | "cookie" | "credential" | "credentials" | "pin" | "hmac" | "signature" | "signing_key"
            | "encryption_key" | "master_key" | "dsn" | "conninfo" | "connection" | "connection_string"
            | "conn_str" | "ssn" | "credit_card" | "card_number" | "cvv"
    ) || ident.split(['_', '.']).any(|s| matches!(s, "password" | "passwd" | "passphrase" | "secret" | "token" | "pwd" | "apikey" | "authorization" | "credential" | "credentials" | "connection" | "conninfo" | "dsn" | "ssn" | "cvv"))
      || ident.rsplit('.').next().is_some_and(|t| t != ident && is_secret_key(t))
}

fn parse_dollar_tag(bytes: &[u8]) -> Option<usize> {
    if bytes.first() != Some(&b'$') { return None; }
    if bytes.get(1) == Some(&b'$') { return Some(2); }
    if !is_ident_start(*bytes.get(1)?) { return None; }
    let mut k = 2usize;
    while k < bytes.len() {
        if bytes[k] == b'$' { return Some(k + 1); }
        if !is_ident_char(bytes[k]) { return None; }
        k += 1;
    }
    None
}

fn redact_emails(s: &str) -> String {
    let is_local = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-');
    let is_dom = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'.';
    let (bytes, mut out, mut i) = (s.as_bytes(), String::with_capacity(s.len()), 0usize);
    while i < bytes.len() {
        if is_local(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_local(bytes[i]) { i += 1; }
            if i < bytes.len() && bytes[i] == b'@' && i > start {
                let (dom_start, mut j) = (i + 1, i + 1);
                while j < bytes.len() && is_dom(bytes[j]) { j += 1; }
                let parts: Vec<&str> = s[dom_start..j].split('.').collect();
                let valid = parts.len() >= 2
                    && parts.last().is_some_and(|t| t.len() >= 2 && t.bytes().all(|b| b.is_ascii_alphabetic()))
                    && parts.iter().all(|p| !p.is_empty() && !p.starts_with('-') && !p.ends_with('-'));
                if valid { out.push_str("[REDACTED_EMAIL]"); i = j; continue; }
            }
            out.push_str(&s[start..i]);
        } else if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
    }
    out
}

fn redact_ssns(s: &str) -> String {
    let (bytes, mut out, mut i) = (s.as_bytes(), String::with_capacity(s.len()), 0usize);
    while i < bytes.len() {
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_digit() && (bytes[i - 1] != b'-' || i >= 2 && bytes[i - 2].is_ascii_alphabetic());
        let next_ok = i + 11 >= bytes.len() || (!bytes[i + 11].is_ascii_digit() && bytes[i + 11] != b'-');
        if prev_ok && next_ok && i + 11 <= bytes.len() && bytes[i..i + 3].iter().all(u8::is_ascii_digit)
            && bytes[i + 3] == b'-' && bytes[i + 4..i + 6].iter().all(u8::is_ascii_digit)
            && bytes[i + 6] == b'-' && bytes[i + 7..i + 11].iter().all(u8::is_ascii_digit)
        { out.push_str("[REDACTED_SSN]"); i += 11; continue; }
        if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
    }
    out
}

fn redact_credit_cards(s: &str) -> String {
    let (bytes, mut out, mut i) = (s.as_bytes(), String::with_capacity(s.len()), 0usize);
    while i < bytes.len() {
        if (i == 0 || !bytes[i - 1].is_ascii_digit()) && bytes[i].is_ascii_digit() {
            let (mut j, mut digits, mut last_sep) = (i, 0usize, false);
            while j < bytes.len() {
                if bytes[j].is_ascii_digit() { digits += 1; last_sep = false; j += 1; }
                else if (bytes[j] == b'-' || bytes[j] == b' ') && !last_sep && bytes.get(j + 1).is_some_and(u8::is_ascii_digit) { last_sep = true; j += 1; }
                else { break; }
            }
            if (13..=19).contains(&digits) && (j >= bytes.len() || !bytes[j].is_ascii_digit()) { out.push_str("[REDACTED_CC]"); i = j; continue; }
        }
        if let Some(ch) = s[i..].chars().next() { out.push(ch); i += ch.len_utf8(); } else { break; }
    }
    out
}
