//! Keyword, punctuation, and statement-reset handlers for `RedactState`.
use super::{dispatch_fn_ident, is_secret_key, KvFrame, RedactState};

impl RedactState {
    pub(super) fn handle_keyword(&mut self, lower: &str, active: bool, prev: (bool, bool, bool, bool)) {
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

    pub(in super::super) fn scan_punct(&mut self, sql: &str, bytes: &[u8], active: bool) -> bool {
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
