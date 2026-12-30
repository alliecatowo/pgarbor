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

    fn handle_keyword(&mut self, lower: &str, active: bool, prev: (bool, bool, bool, bool)) {
        let (prev_saw_create, prev_saw_create_or, was_saw_execute, prev_just_exec) = prev;
        match lower {
            "create" => { self.saw_create = true; self.saw_create_or = false; self.saw_create_fn = false; self.saw_fn_as = false; }
            "or" if prev_saw_create => { self.saw_create = true; self.saw_create_or = true; }
            "replace" if prev_saw_create_or => { self.saw_create = true; }
            "function" | "procedure" if prev_saw_create && !was_saw_execute => { self.saw_create_fn = true; self.saw_fn_as = false; }
            "as" if self.saw_create_fn && self.paren_depth == 0 => { self.saw_fn_as = true; }
            "as" if prev_just_exec && self.exec_cast_parens.last() == Some(&self.paren_depth) => {
                self.exec_cast_expect = true;
                self.exec_cast_saw_dot = false;
                self.exec_cast_typmod_depth = None;
            }
            "using" if prev_just_exec || self.exec_dyn => {
                self.exec_dyn = true;
                self.exec_dyn_secret |= self.last_exec_secret;
            }
            "insert" => {
                self.saw_insert = true; self.saw_update = false; self.saw_update_set = false; self.saw_update_set_lhs = false;
                self.saw_do = false; self.saw_execute = false; self.in_insert_from = false;
                self.pending_cols.clear(); self.insert_cols.clear(); self.values_cols = None; self.select_cols = None;
            }
            "update" => {
                self.saw_insert = false; self.saw_update = true; self.saw_update_set = false; self.saw_update_set_lhs = false;
                self.saw_do = false; self.saw_execute = false; self.in_insert_from = false;
                self.pending_cols.clear(); self.insert_cols.clear(); self.values_cols = None; self.select_cols = None;
            }
            "nothing" => { self.saw_do = false; }
            "set" if self.saw_update => { self.saw_update_set = true; self.saw_update_set_lhs = true; self.pending_cols.clear(); self.values_cols = None; }
            "where" if self.saw_update_set && self.paren_depth == 0 => {
                self.saw_update_set = false; self.saw_update_set_lhs = false; self.saw_update = false;
                self.pending_cols.clear(); self.values_cols = None;
            }
            "values" if !self.pending_cols.is_empty() => {
                self.values_cols = Some((std::mem::take(&mut self.pending_cols), 0, true));
                self.saw_insert = false;
                self.last_ident.clear();
            }
            "select" => {
                if self.saw_insert && !self.in_insert_from && (!self.pending_cols.is_empty() || !self.insert_cols.is_empty()) && self.paren_depth <= 1 {
                    if !self.pending_cols.is_empty() { self.insert_cols = std::mem::take(&mut self.pending_cols); }
                    self.select_cols = Some((self.insert_cols.clone(), 0, self.paren_depth));
                    self.last_ident.clear();
                }
                if let Some(top) = self.secret_rhs_frames.last_mut() && self.paren_depth == top.0 { top.1 = true; }
            }
            "union" | "intersect" | "except" => {
                if self.saw_insert && self.paren_depth == 0 { self.in_insert_from = false; self.select_cols = None; }
                if let Some(top) = self.secret_rhs_frames.last_mut() && self.paren_depth == top.0 { top.1 = true; }
            }
            "from" | "where" | "group" | "having" | "order" | "limit" | "offset" | "returning" => {
                if let Some((_, _, sd)) = self.select_cols && self.paren_depth == sd {
                    self.select_cols = None;
                    if lower == "returning" { self.saw_insert = false; self.insert_cols.clear(); }
                    else if self.paren_depth == 0 { self.in_insert_from = true; }
                }
                if let Some((_, _, false)) = self.values_cols && self.paren_depth == 1 { self.values_cols = None; }
                if let Some(top) = self.secret_rhs_frames.last_mut() && self.paren_depth == top.0 { top.1 = false; }
            }
            "case" => { self.case_stack.push((self.paren_depth, active, false)); }
            "when" => { if let Some(top) = self.case_stack.last_mut() && self.paren_depth == top.0 { top.2 = false; } }
            "then" | "else" => { if let Some(top) = self.case_stack.last_mut() && self.paren_depth == top.0 { top.2 = true; } }
            "end" => { if self.case_stack.last().is_some_and(|&(d, _, _)| d == self.paren_depth) { self.case_stack.pop(); } }
            "do" => { self.saw_do = true; }
            "execute" => { self.saw_execute = true; }
            _ => dispatch_fn_ident(lower, &mut self.pending_set_cfg, &mut self.pending_kv_fn, &mut self.pending_wrap_fn),
        }
    }

    pub(super) fn scan_punct(&mut self, sql: &str, bytes: &[u8], active: bool) -> bool {
        let b = bytes[self.i];
        if b == b'|' && bytes.get(self.i + 1) == Some(&b'|') {
            self.pending_set_cfg = false; self.pending_kv_fn = false; self.pending_wrap_fn = false;
            self.saw_json_arrow = false; self.saw_do = false; self.saw_execute = false;
            self.saw_execute_schema = false; self.saw_execute_dot = false; self.saw_do_lang = false;
            self.saw_exec_cast_kw = false;
            if self.just_saw_exec_lit || self.exec_dyn {
                self.exec_dyn = true;
                self.exec_dyn_secret |= self.last_exec_secret;
                self.just_saw_exec_lit = false;
            }
            self.exec_cast_expect = false; self.exec_cast_after_ident = false;
            self.exec_cast_saw_dot = false; self.exec_cast_typmod_depth = None;
            self.out.push_str("||");
            self.i += 2;
            return false;
        }
        if b == b':' && bytes.get(self.i + 1) == Some(&b':') {
            self.pending_set_cfg = false; self.pending_kv_fn = false; self.pending_wrap_fn = false;
            self.saw_json_arrow = false; self.saw_do = false; self.saw_execute = false;
            self.saw_execute_schema = false; self.saw_execute_dot = false; self.saw_do_lang = false;
            self.saw_exec_cast_kw = false;
            self.exec_cast_expect = self.just_saw_exec_lit;
            self.just_saw_exec_lit = false;
            self.exec_cast_after_ident = false; self.exec_cast_saw_dot = false; self.exec_cast_typmod_depth = None;
            self.out.push_str("::");
            self.i += 2;
            return false;
        }
        if !b.is_ascii_whitespace() && b != b'(' { self.pending_set_cfg = false; self.pending_kv_fn = false; self.pending_wrap_fn = false; }
        if !b.is_ascii_whitespace() { self.saw_json_arrow = false; self.saw_do = false; self.saw_do_lang = false; self.saw_execute_dot = false; }
        if !b.is_ascii_whitespace() && b != b'(' { self.saw_execute = false; self.saw_exec_cast_kw = false; }
        if !b.is_ascii_whitespace() && b != b'.' { self.saw_execute_schema = false; }
        let keep_exec_cast = b.is_ascii_whitespace()
            || (b == b'.' && self.exec_cast_after_ident && !self.exec_cast_saw_dot)
            || (b == b'(' && self.exec_cast_after_ident && self.exec_cast_typmod_depth.is_none())
            || (self.exec_cast_typmod_depth.is_some() && (b.is_ascii_digit() || b == b',' || b == b')'));
        if !keep_exec_cast && b != b')' {
            self.just_saw_exec_lit = false;
            self.exec_cast_expect = false;
            self.exec_cast_after_ident = false;
            self.exec_cast_saw_dot = false;
            self.exec_cast_typmod_depth = None;
        } else if !b.is_ascii_whitespace() && b != b'.' && b != b'(' && b != b')' && self.exec_cast_typmod_depth.is_none() {
            self.exec_cast_expect = false;
            self.exec_cast_after_ident = false;
            self.exec_cast_saw_dot = false;
        }
        match b {
            b'.' => {
                if self.saw_execute_schema {
                    self.saw_execute_schema = false;
                    self.saw_execute_dot = true;
                } else if self.exec_cast_after_ident && !self.exec_cast_saw_dot {
                    self.exec_cast_after_ident = false;
                    self.exec_cast_saw_dot = true;
                    self.exec_cast_expect = true;
                    self.just_saw_exec_lit = false;
                }
            }
            b'(' => {
                self.paren_depth += 1;
                if self.saw_exec_cast_kw {
                    self.saw_exec_cast_kw = false;
                    self.pending_wrap_fn = false;
                    self.exec_cast_parens.push(self.paren_depth);
                    self.saw_execute = true;
                } else if self.exec_cast_after_ident && self.exec_cast_typmod_depth.is_none() {
                    self.exec_cast_typmod_depth = Some(self.paren_depth);
                    self.exec_cast_after_ident = false;
                } else if self.pending_set_cfg { self.pending_set_cfg = false; self.set_cfg_stack.push((1, self.paren_depth)); }
                else if self.pending_kv_fn { self.pending_kv_fn = false; self.kv_frames.push(KvFrame { depth: self.paren_depth, arg_idx: 0, key_is_secret: false }); }
                else if self.pending_wrap_fn {
                    self.pending_wrap_fn = false;
                    if active { self.secret_fn_depths.push(self.paren_depth); }
                } else if self.saw_update_set && !self.saw_update_set_lhs && is_secret_key(&self.last_ident) && self.values_cols.is_none() {
                    self.secret_rhs_frames.push((self.paren_depth, true));
                } else if ((self.saw_insert && self.select_cols.is_none() && self.values_cols.is_none()) || (self.saw_update_set && self.saw_update_set_lhs))
                    && self.paren_depth == 1 && self.pending_cols.is_empty()
                { self.capturing_cols = true; }
            }
            b'=' => {
                if self.saw_update_set && self.paren_depth == 0 {
                    self.saw_update_set_lhs = false;
                    if !self.pending_cols.is_empty() {
                        self.values_cols = Some((std::mem::take(&mut self.pending_cols), 0, false));
                        self.last_ident.clear();
                    }
                }
            }
            b')' => {
                if self.exec_cast_typmod_depth == Some(self.paren_depth) {
                    self.exec_cast_typmod_depth = None;
                } else if self.exec_cast_typmod_depth.is_none() {
                    self.exec_cast_expect = false;
                    self.exec_cast_after_ident = false;
                    self.exec_cast_saw_dot = false;
                    if self.exec_cast_parens.last() == Some(&self.paren_depth) {
                        self.exec_cast_parens.pop();
                    }
                }
                if self.capturing_cols && self.paren_depth == 1 { self.capturing_cols = false; }
                if self.paren_depth == 1 {
                    match self.values_cols.as_mut() {
                        Some((_, idx, true)) => *idx = 0,
                        Some((_, _, false)) => self.values_cols = None,
                        None => {}
                    }
                }
                if let Some((_, _, sd)) = self.select_cols && self.paren_depth == sd { self.select_cols = None; }
                if self.set_cfg_stack.last().is_some_and(|&(_, d)| d == self.paren_depth) { self.set_cfg_stack.pop(); }
                if self.kv_frames.last().is_some_and(|f| f.depth == self.paren_depth) { self.kv_frames.pop(); }
                if self.secret_fn_depths.last().is_some_and(|&d| d == self.paren_depth) { self.secret_fn_depths.pop(); }
                if self.secret_rhs_frames.last().is_some_and(|&(d, _)| d == self.paren_depth) { self.secret_rhs_frames.pop(); }
                self.paren_depth = self.paren_depth.saturating_sub(1);
                let keep = self.values_cols.is_none() && is_secret_key(&self.last_ident)
                    && bytes[self.i + 1..].iter().find(|b| !b.is_ascii_whitespace()).is_some_and(|&c| matches!(c, b'=' | b'!' | b'<' | b'>' | b'l' | b'L' | b'i' | b'I'));
                if !keep && self.secret_fn_depths.is_empty() { self.last_ident.clear(); }
            }
            b',' => {
                if let Some((_, idx, _)) = self.values_cols.as_mut() && self.paren_depth == 1 { *idx += 1; }
                if let Some((_, idx, sd)) = self.select_cols.as_mut() && self.paren_depth == *sd { *idx += 1; }
                if let Some(top) = self.kv_frames.last_mut() && self.paren_depth == top.depth {
                    top.arg_idx += 1;
                    if top.arg_idx % 2 == 0 { top.key_is_secret = false; }
                    self.last_ident.clear();
                } else if let Some(top) = self.set_cfg_stack.last_mut() && self.paren_depth == top.1 {
                    top.0 = match top.0 { 2 => 3, _ => 0 };
                } else if self.secret_fn_depths.last().is_none_or(|&d| self.paren_depth < d) {
                    if self.saw_update_set && self.paren_depth == 0 { self.saw_update_set_lhs = true; }
                    self.last_ident.clear();
                }
            }
            b';' => self.reset_statement(),
            _ => {}
        }
        if let Some(ch) = sql[self.i..].chars().next() {
            self.out.push(ch);
            self.i += ch.len_utf8();
            false
        } else {
            true
        }
    }

    fn reset_statement(&mut self) {
        self.last_ident.clear();
        self.saw_insert = false;
        self.saw_update = false;
        self.saw_update_set = false;
        self.saw_update_set_lhs = false;
        self.capturing_cols = false;
        self.in_insert_from = false;
        self.saw_do = false;
        self.saw_execute = false;
        self.saw_execute_schema = false;
        self.saw_execute_dot = false;
        self.saw_do_lang = false;
        self.saw_json_arrow = false;
        self.exec_dyn = false;
        self.exec_dyn_secret = false;
        self.just_saw_exec_lit = false;
        self.last_exec_secret = false;
        self.exec_concat_tail.clear();
        self.exec_cast_expect = false;
        self.exec_cast_after_ident = false;
        self.exec_cast_saw_dot = false;
        self.exec_cast_typmod_depth = None;
        self.saw_exec_cast_kw = false;
        self.exec_cast_parens.clear();
        self.saw_create = false;
        self.saw_create_or = false;
        self.saw_create_fn = false;
        self.saw_fn_as = false;
        self.pending_cols.clear();
        self.insert_cols.clear();
        self.values_cols = None;
        self.select_cols = None;
        self.set_cfg_stack.clear();
        self.kv_frames.clear();
        self.secret_fn_depths.clear();
        self.secret_rhs_frames.clear();
        self.case_stack.clear();
        self.pending_set_cfg = false;
        self.pending_kv_fn = false;
        self.pending_wrap_fn = false;
    }
}
