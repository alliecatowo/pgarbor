//! Stateful SQL lexer/redactor extracted from `capsule_redact::redact_sql_depth`.
use super::{
    decode_pg_unicode_escapes, dispatch_fn_ident, emit_pii_or_raw, escape_e_str,
    is_exec_dyn_fn, is_ident_char, is_secret_json_key, is_secret_key, is_skip_ident,
    parse_dollar_tag, parse_uescape, push_exec_tail, redact_pii_text, redact_sql_depth,
    sql_mentions_secret, unescape_e_str, KvFrame,
};

pub(super) struct RedactState {
    depth: usize,
    pub(super) out: String,
    pub(super) secret_params: Vec<usize>,
    pub(super) i: usize,
    last_ident: String,
    pending_cols: Vec<String>,
    insert_cols: Vec<String>,
    values_cols: Option<(Vec<String>, usize, bool)>,
    select_cols: Option<(Vec<String>, usize, usize)>,
    saw_insert: bool,
    saw_update: bool,
    saw_update_set: bool,
    saw_update_set_lhs: bool,
    capturing_cols: bool,
    paren_depth: usize,
    in_insert_from: bool,
    saw_do: bool,
    saw_execute: bool,
    saw_execute_schema: bool,
    saw_execute_dot: bool,
    saw_do_lang: bool,
    exec_dyn: bool,
    exec_dyn_secret: bool,
    just_saw_exec_lit: bool,
    last_exec_secret: bool,
    exec_cast_expect: bool,
    exec_cast_after_ident: bool,
    exec_cast_saw_dot: bool,
    exec_cast_typmod_depth: Option<usize>,
    saw_exec_cast_kw: bool,
    exec_cast_parens: Vec<usize>,
    exec_concat_tail: String,
    saw_create: bool,
    saw_create_or: bool,
    saw_create_fn: bool,
    saw_fn_as: bool,
    pending_set_cfg: bool,
    set_cfg_stack: Vec<(u8, usize)>,
    pending_kv_fn: bool,
    kv_frames: Vec<KvFrame>,
    pending_wrap_fn: bool,
    secret_fn_depths: Vec<usize>,
    secret_rhs_frames: Vec<(usize, bool)>,
    case_stack: Vec<(usize, bool, bool)>,
    pub(super) saw_json_arrow: bool,
}

impl RedactState {
    pub(super) fn new(capacity: usize, depth: usize) -> Self {
        Self {
            depth,
            out: String::with_capacity(capacity),
            secret_params: Vec::new(),
            i: 0,
            last_ident: String::new(),
            pending_cols: Vec::new(),
            insert_cols: Vec::new(),
            values_cols: None,
            select_cols: None,
            saw_insert: false,
            saw_update: false,
            saw_update_set: false,
            saw_update_set_lhs: false,
            capturing_cols: false,
            paren_depth: 0,
            in_insert_from: false,
            saw_do: false,
            saw_execute: false,
            saw_execute_schema: false,
            saw_execute_dot: false,
            saw_do_lang: false,
            exec_dyn: false,
            exec_dyn_secret: false,
            just_saw_exec_lit: false,
            last_exec_secret: false,
            exec_cast_expect: false,
            exec_cast_after_ident: false,
            exec_cast_saw_dot: false,
            exec_cast_typmod_depth: None,
            saw_exec_cast_kw: false,
            exec_cast_parens: Vec::new(),
            exec_concat_tail: String::new(),
            saw_create: false,
            saw_create_or: false,
            saw_create_fn: false,
            saw_fn_as: false,
            pending_set_cfg: false,
            set_cfg_stack: Vec::new(),
            pending_kv_fn: false,
            kv_frames: Vec::new(),
            pending_wrap_fn: false,
            secret_fn_depths: Vec::new(),
            secret_rhs_frames: Vec::new(),
            case_stack: Vec::new(),
            saw_json_arrow: false,
        }
    }

    pub(super) fn is_active(&self) -> bool {
        self.set_cfg_stack.last().is_some_and(|&(st, _)| st == 3)
            || self.kv_frames.last().is_some_and(|f| f.arg_idx % 2 == 1 && f.key_is_secret)
            || !self.secret_fn_depths.is_empty()
            || self.secret_rhs_frames.last().is_some_and(|&(_, on)| on)
            || self.case_stack.last().is_some_and(|&(_, sec, res)| sec && res)
            || is_secret_key(&self.last_ident)
            || self.values_cols.as_ref().and_then(|(c, idx, _)| c.get(*idx)).is_some_and(|n| is_secret_key(n))
            || self.select_cols.as_ref().and_then(|(c, idx, _)| c.get(*idx)).is_some_and(|n| is_secret_key(n))
    }

    pub(super) fn clear_last_ident(&mut self) {
        self.last_ident.clear();
    }

    pub(super) fn scan_quoted_ident(&mut self, sql: &str, bytes: &[u8]) {
        let is_uni = bytes[self.i] != b'"';
        let s = self.i;
        if is_uni { self.i += 2; }
        self.i += 1;
        let cs = self.i;
        let (mut inner_end, mut has_close) = (self.i, false);
        while self.i < bytes.len() {
            if bytes[self.i] == b'"' {
                inner_end = self.i;
                self.i += 1;
                if bytes.get(self.i) == Some(&b'"') { self.i += 1; continue; }
                has_close = true;
                break;
            }
            self.i += 1;
        }
        let inner = &sql[cs..if has_close { inner_end } else { self.i }];
        let mut uesc_char = '\\';
        if is_uni && has_close && let Some((end_pos, ec)) = parse_uescape(sql, self.i) {
            uesc_char = ec;
            self.i = end_pos;
        }
        self.out.push_str(&sql[s..self.i]);
        let unq = inner.replace("\"\"", "\"");
        let lower = if is_uni { decode_pg_unicode_escapes(&unq, uesc_char) } else { unq }.to_ascii_lowercase();
        self.pending_set_cfg = false;
        self.pending_kv_fn = false;
        self.pending_wrap_fn = false;
        self.saw_json_arrow = false;
        let was_saw_execute = self.saw_execute;
        let was_saw_execute_dot = self.saw_execute_dot;
        self.saw_execute = false;
        self.saw_execute_schema = false;
        self.saw_execute_dot = false;
        self.saw_exec_cast_kw = false;
        if self.saw_do_lang { self.saw_do_lang = false; } else { self.saw_do = false; }
        if was_saw_execute || was_saw_execute_dot {
            if is_exec_dyn_fn(&lower) {
                self.exec_dyn = true;
            } else if was_saw_execute && lower == "pg_catalog" {
                self.saw_execute_schema = true;
            }
        }
        let prev_exec_cast_expect = self.exec_cast_expect;
        self.exec_cast_expect = false;
        self.exec_cast_after_ident = prev_exec_cast_expect;
        self.just_saw_exec_lit = prev_exec_cast_expect;
        if !prev_exec_cast_expect {
            self.exec_cast_saw_dot = false;
            self.exec_cast_typmod_depth = None;
        }
        dispatch_fn_ident(&lower, &mut self.pending_set_cfg, &mut self.pending_kv_fn, &mut self.pending_wrap_fn);
        if self.capturing_cols && self.paren_depth == 1 { self.pending_cols.push(lower.clone()); }
        if !is_skip_ident(&lower) { self.last_ident = lower; }
    }

    pub(super) fn scan_single_quoted(&mut self, sql: &str, bytes: &[u8], active: bool) {
        let b = bytes[self.i];
        let is_uni = (b == b'U' || b == b'u') && bytes.get(self.i + 1) == Some(&b'&');
        let is_esc = !is_uni && b != b'\'';
        if is_uni { self.out.push(b as char); self.out.push('&'); self.i += 2; }
        else if is_esc { self.out.push(b as char); self.i += 1; }
        self.out.push('\'');
        self.i += 1;
        let cs = self.i;
        while self.i < bytes.len() {
            if is_esc && bytes[self.i] == b'\\' && self.i + 1 < bytes.len() { self.i += 2; continue; }
            if bytes[self.i] == b'\'' {
                if bytes.get(self.i + 1) == Some(&b'\'') { self.i += 2; continue; }
                break;
            }
            self.i += 1;
        }
        let inner = &sql[cs..self.i];
        let has_close = self.i < bytes.len();
        if has_close { self.i += 1; }
        let (mut uesc_suffix, mut uesc_char) = (None::<&str>, '\\');
        if is_uni && has_close && let Some((end_pos, ec)) = parse_uescape(sql, self.i) {
            uesc_char = ec;
            uesc_suffix = Some(&sql[self.i..end_pos]);
            self.i = end_pos;
        }
        let decoded_owned = if is_uni { Some(decode_pg_unicode_escapes(&inner.replace("''", "'"), uesc_char)) }
            else if is_esc { Some(unescape_e_str(inner)) } else { None };
        let logical_lower = decoded_owned.as_deref().unwrap_or(inner).to_ascii_lowercase();
        let is_arrow = self.saw_json_arrow;
        self.saw_json_arrow = false;
        let was_lang_name = self.saw_do_lang;
        let was_fn_body = !was_lang_name && self.saw_fn_as;
        let was_exec_start = !was_lang_name && self.saw_execute;
        let was_dyn_exec = !was_lang_name && self.exec_dyn;
        let was_exec_body = !was_lang_name && (self.saw_do || was_exec_start || was_fn_body || (was_dyn_exec && !self.exec_dyn_secret));
        if was_lang_name { self.saw_do_lang = false; }
        else { self.saw_do = false; self.saw_execute = false; self.saw_execute_schema = false; self.saw_execute_dot = false; }
        self.just_saw_exec_lit = false;
        self.exec_cast_expect = false;
        self.exec_cast_after_ident = false;
        self.exec_cast_saw_dot = false;
        self.exec_cast_typmod_depth = None;
        self.saw_exec_cast_kw = false;
        if was_fn_body { self.saw_fn_as = false; self.saw_create_fn = false; }
        if was_dyn_exec && self.exec_dyn_secret {
            self.out.push_str("[REDACTED_SECRET]");
        } else if was_exec_body && !active {
            let decoded_body = decoded_owned.unwrap_or_else(|| inner.replace("''", "'"));
            let mut redact_whole = false;
            if was_exec_start || was_dyn_exec {
                push_exec_tail(&mut self.exec_concat_tail, &decoded_body);
                let mentions = sql_mentions_secret(&decoded_body) || sql_mentions_secret(&self.exec_concat_tail);
                if was_dyn_exec {
                    if mentions {
                        self.exec_dyn_secret = true;
                        redact_whole = true;
                    }
                } else {
                    self.just_saw_exec_lit = true;
                    self.last_exec_secret = mentions;
                }
            }
            if redact_whole {
                self.out.push_str("[REDACTED_SECRET]");
            } else {
                let (mut red, _) = redact_sql_depth(&decoded_body, self.depth + 1);
                if was_dyn_exec { red = redact_pii_text(&red); }
                if is_esc { self.out.push_str(&escape_e_str(&red)); } else { self.out.push_str(&red.replace('\'', "''")); }
            }
        } else if self.set_cfg_stack.last().is_some_and(|&(st, d)| st == 1 && self.paren_depth >= d) {
            emit_pii_or_raw(&mut self.out, inner, decoded_owned.as_deref(), is_esc);
            if is_secret_key(&logical_lower) && let Some(top) = self.set_cfg_stack.last_mut() { top.0 = 2; }
        } else if self.kv_frames.last().is_some_and(|f| self.paren_depth >= f.depth && f.arg_idx % 2 == 0) {
            emit_pii_or_raw(&mut self.out, inner, decoded_owned.as_deref(), is_esc);
            if let Some(top) = self.kv_frames.last_mut() { top.key_is_secret |= is_secret_key(&logical_lower); }
        } else if active {
            self.out.push_str("[REDACTED_SECRET]");
        } else {
            emit_pii_or_raw(&mut self.out, inner, decoded_owned.as_deref(), is_esc);
            if is_arrow && is_secret_json_key(&logical_lower) { self.last_ident = "secret".into(); }
            else if sql[self.i..].trim_start().starts_with("=>") { self.last_ident = logical_lower; }
        }
        if has_close { self.out.push('\''); }
        if let Some(suf) = uesc_suffix { self.out.push_str(suf); }
    }

    pub(super) fn scan_dollar(&mut self, sql: &str, bytes: &[u8], active: bool) -> bool {
        if let Some(tag_len) = parse_dollar_tag(&bytes[self.i..]) {
            let tag = &sql[self.i..self.i + tag_len];
            self.out.push_str(tag);
            self.i += tag_len;
            let cs = self.i;
            let (end, adv) = sql[self.i..].find(tag).map_or((bytes.len(), 0), |rel| (self.i + rel, tag_len));
            let inner = &sql[cs..end];
            let is_arrow = self.saw_json_arrow;
            self.saw_json_arrow = false;
            let was_fn_body = self.saw_fn_as;
            let was_exec_start = self.saw_execute;
            let was_dyn_exec = self.exec_dyn;
            let was_exec_body = self.saw_do || was_exec_start || was_fn_body || (was_dyn_exec && !self.exec_dyn_secret);
            self.saw_do = false;
            self.saw_execute = false;
            self.saw_execute_schema = false;
            self.saw_execute_dot = false;
            self.saw_do_lang = false;
            self.just_saw_exec_lit = false;
            self.exec_cast_expect = false;
            self.exec_cast_after_ident = false;
            self.exec_cast_saw_dot = false;
            self.exec_cast_typmod_depth = None;
            self.saw_exec_cast_kw = false;
            if was_fn_body { self.saw_fn_as = false; self.saw_create_fn = false; }
            if was_dyn_exec && self.exec_dyn_secret {
                self.out.push_str("[REDACTED_SECRET]");
            } else if was_exec_body && !active {
                let mut redact_whole = false;
                if was_exec_start || was_dyn_exec {
                    push_exec_tail(&mut self.exec_concat_tail, inner);
                    let mentions = sql_mentions_secret(inner) || sql_mentions_secret(&self.exec_concat_tail);
                    if was_dyn_exec {
                        if mentions {
                            self.exec_dyn_secret = true;
                            redact_whole = true;
                        }
                    } else {
                        self.just_saw_exec_lit = true;
                        self.last_exec_secret = mentions;
                    }
                }
                if redact_whole {
                    self.out.push_str("[REDACTED_SECRET]");
                } else {
                    let mut red = redact_sql_depth(inner, self.depth + 1).0;
                    if was_dyn_exec { red = redact_pii_text(&red); }
                    self.out.push_str(&red);
                }
            } else if self.set_cfg_stack.last().is_some_and(|&(st, d)| st == 1 && self.paren_depth >= d) {
                self.out.push_str(&redact_pii_text(inner));
                if is_secret_key(&inner.to_ascii_lowercase()) && let Some(top) = self.set_cfg_stack.last_mut() { top.0 = 2; }
            } else if self.kv_frames.last().is_some_and(|f| self.paren_depth >= f.depth && f.arg_idx % 2 == 0) {
                self.out.push_str(&redact_pii_text(inner));
                if let Some(top) = self.kv_frames.last_mut() { top.key_is_secret |= is_secret_key(&inner.to_ascii_lowercase()); }
            } else if active {
                self.out.push_str("[REDACTED_SECRET]");
            } else {
                self.out.push_str(&redact_pii_text(inner));
                if is_arrow && is_secret_json_key(&inner.to_ascii_lowercase()) { self.last_ident = "secret".into(); }
            }
            if adv > 0 { self.out.push_str(tag); self.i = end + adv; return false; }
            true
        } else {
            let s = self.i;
            self.i += 1;
            self.saw_json_arrow = false;
            self.just_saw_exec_lit = false;
            self.exec_cast_expect = false;
            self.exec_cast_after_ident = false;
            self.exec_cast_saw_dot = false;
            self.exec_cast_typmod_depth = None;
            self.saw_exec_cast_kw = false;
            while self.i < bytes.len() && bytes[self.i].is_ascii_digit() { self.i += 1; }
            self.out.push_str(&sql[s..self.i]);
            if self.i > s + 1 && (active || (self.exec_dyn && self.exec_dyn_secret)) && let Ok(n) = sql[s + 1..self.i].parse::<usize>() {
                self.secret_params.push(n);
            }
            false
        }
    }

    pub(super) fn scan_ident(&mut self, sql: &str, bytes: &[u8], active: bool) {
        let s = self.i;
        self.i += 1;
        while self.i < bytes.len() && is_ident_char(bytes[self.i]) { self.i += 1; }
        let word = &sql[s..self.i];
        self.out.push_str(word);
        let lower = word.to_ascii_lowercase();
        self.pending_set_cfg = false;
        self.pending_kv_fn = false;
        self.pending_wrap_fn = false;
        self.saw_json_arrow = false;
        let keep_do_for_lang = self.saw_do && lower == "language";
        let consume_lang_name = self.saw_do_lang;
        let was_saw_execute = self.saw_execute;
        let was_saw_execute_dot = self.saw_execute_dot;
        let prev_saw_create = self.saw_create;
        let prev_saw_create_or = self.saw_create_or;
        self.saw_create = false;
        self.saw_create_or = false;
        self.saw_do_lang = keep_do_for_lang;
        self.saw_execute = false;
        self.saw_execute_schema = false;
        self.saw_execute_dot = false;
        self.saw_exec_cast_kw = false;
        if !keep_do_for_lang && !consume_lang_name { self.saw_do = false; }
        let prev_just_exec = self.just_saw_exec_lit;
        let prev_exec_cast_expect = self.exec_cast_expect;
        let prev_exec_cast_ident = self.exec_cast_after_ident;
        self.just_saw_exec_lit = false;
        self.exec_cast_expect = false;
        self.exec_cast_after_ident = false;
        if prev_exec_cast_expect || (prev_exec_cast_ident && lower == "varying") {
            self.just_saw_exec_lit = true;
            self.exec_cast_after_ident = true;
        } else {
            self.exec_cast_saw_dot = false;
            self.exec_cast_typmod_depth = None;
        }
        if was_saw_execute || was_saw_execute_dot {
            if is_exec_dyn_fn(&lower) || (was_saw_execute && lower == "select") {
                self.exec_dyn = true;
            } else if was_saw_execute && lower == "cast" {
                self.saw_exec_cast_kw = true;
            } else if was_saw_execute && lower == "pg_catalog" {
                self.saw_execute_schema = true;
            } else if was_saw_execute && matches!(lower.as_str(), "function" | "procedure") {
                self.exec_dyn = false;
                self.exec_dyn_secret = false;
                self.last_exec_secret = false;
                self.exec_concat_tail.clear();
            }
        }
        self.handle_keyword(&lower, active, (prev_saw_create, prev_saw_create_or, was_saw_execute, prev_just_exec));
        if self.capturing_cols && self.paren_depth == 1 { self.pending_cols.push(lower.clone()); }
        if !is_skip_ident(&lower) { self.last_ident = lower; }
    }
}

#[path = "capsule_redact_sql_punct.rs"]
mod punct;
