use std::collections::HashSet;

use pgarbor_common::{PgError, Result};
use pgarbor_types::json::Jsonb;
use sqlparser::tokenizer::{Token, TokenWithSpan};

use super::{
    behavior_target, close_of, eat_format, is_clause_word, is_json, keyword, mark_cte_names,
    num_value, object, one_column_alias, quoted, split_commas, starts_clause, str_value, synth,
    value_format, word, Args, Cursor, Rewriter,
};
use crate::table_layout::{
    SyntaxMarker, SyntaxMarkerEntry, IS_JSON_PLACEHOLDER, JSON_CTOR_UNIQUE_PLACEHOLDER,
    OUTPUT_FORMAT_PLACEHOLDER, SQLJSON_PLACEHOLDER,
};

impl Rewriter<'_> {
    pub(super) fn position(&self, t: &TokenWithSpan) -> u32 {
        self.src.char_pos(t.span.start).unwrap_or(0)
    }

    /// Position of the token the cursor is at: where a name that follows `AS` starts.
    fn name_position(&self, c: &Cursor) -> u32 {
        c.toks.get(c.at).map_or(0, |t| self.position(t))
    }

    pub(super) fn error_at(&self, e: PgError, t: &TokenWithSpan) -> PgError {
        match self.src.char_pos(t.span.start) {
            Some(p) => e.with_position(p),
            None => e,
        }
    }

    pub(super) fn near(&self, c: &Cursor, name: &TokenWithSpan) -> PgError {
        match c.toks.get(c.at) {
            Some(t) => {
                let e = PgError::syntax(format!("syntax error at or near \"{}\"", t.token), None);
                self.error_at(e, t)
            }
            None => self.error_at(PgError::syntax("syntax error at or near \")\"", None), name),
        }
    }

    pub(super) fn expand(
        &mut self,
        toks: &[TokenWithSpan],
        base: usize,
        parens: &[Option<usize>],
        table_factors: Option<&[bool]>,
    ) -> Result<Vec<TokenWithSpan>> {
        pgarbor_common::stack::check()?;
        // Not sized for all of `toks`: every level of a nest would reserve room for the levels below.
        let mut out: Vec<TokenWithSpan> = Vec::new();
        let mut cte_names = HashSet::new();
        let mut i = 0;
        while i < toks.len() {
            let t = &toks[i];
            let w = word(t);
            if w.as_deref() == Some("WITH") {
                mark_cte_names(toks, base, parens, i, &mut cte_names);
            }
            if w.as_deref() == Some("IS")
                && let Some((marker, used)) = is_json(&toks[i..]) {
                    // Both halves are postfix, so what follows applies to the whole predicate.
                    let last = &toks[i + used - 1];
                    self.markers.push(SyntaxMarkerEntry { span: last.span, marker });
                    out.push(t.clone());
                    out.push(keyword("NULL", t));
                    out.push(keyword("IN", t));
                    out.push(synth(Token::LParen, last));
                    out.push(quoted(IS_JSON_PLACEHOLDER, last));
                    out.push(synth(Token::RParen, last));
                    i += used;
                    continue;
                }
            // `WITH UNIQUE KEYS` has already marked its constructor token in `syntax_markers`.
            let marked = self.markers.iter().find_map(|entry| {
                if entry.span == t.span {
                    match &entry.marker {
                        SyntaxMarker::JsonOutputFormat { name, unique: true, .. } => {
                            Some(name.to_ascii_uppercase())
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            });
            let candidate = marked.as_deref().or(w.as_deref());
            let is_target = matches!(
                candidate,
                Some(
                    "JSON_VALUE"
                        | "JSON_QUERY"
                        | "JSON_EXISTS"
                        | "JSON_TABLE"
                        | "JSON_ARRAY"
                        | "JSON"
                        | "JSON_OBJECT"
                        | "JSON_ARRAYAGG"
                        | "JSON_OBJECTAGG"
                        | "JSON_SERIALIZE"
                )
            );
            let qualified = i > 0 && matches!(toks[i - 1].token, Token::Period | Token::DoubleColon);
            // `AS name(...)` is an alias, not a call.
            let alias = i > 0 && word(&toks[i - 1]).as_deref() == Some("AS");
            let call = is_target
                && !qualified
                && !alias
                && !cte_names.contains(&i)
                && matches!(toks.get(i + 1).map(|t| &t.token), Some(Token::LParen));
            let end = if call { parens[base + i + 1].map(|g| g - base) } else { None };
            if let (Some(name), Some(end)) = (candidate, end) {
                let inner = &toks[i + 2..end];
                let inner_base = base + i + 2;
                let replaced = match name {
                    "JSON_VALUE" | "JSON_QUERY" | "JSON_EXISTS" => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        Some(self.query_function(name, t, &inner)?)
                    }
                    // Only a table reference can be JSON_TABLE; anywhere else the grammar stops at its `(`.
                    "JSON_TABLE" if !(i > 0 && table_factors.is_some_and(|tf| tf[base + i])) => {
                        let at = toks.get(i + 1).unwrap_or(t);
                        return Err(self.error_at(PgError::syntax("syntax error at or near \"(\"", None), at));
                    }
                    "JSON_TABLE" => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        Some(self.table(t, &inner)?)
                    }
                    "JSON_ARRAY" if matches!(inner.first().and_then(word).as_deref(), Some("SELECT" | "WITH" | "VALUES" | "TABLE")) => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        Some(self.array_query(t, &inner)?)
                    }
                    "JSON" if inner.is_empty() => {
                        // PG `json_expr`: the grammar wants a value before the `)`.
                        let close = toks.get(end).unwrap_or(t);
                        return Err(self.error_at(PgError::syntax("syntax error at or near \")\"", None), close));
                    }
                    "JSON" => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        self.constructor(t, &inner)?
                    }
                    "JSON_ARRAY" | "JSON_OBJECT" | "JSON_ARRAYAGG" | "JSON_OBJECTAGG" | "JSON_SERIALIZE" => {
                        let inner = self.expand(inner, inner_base, parens, table_factors)?;
                        let object = matches!(name, "JSON_OBJECT" | "JSON_OBJECTAGG");
                        let (args, output) = self.format_values(&inner, object)?;
                        let named = match output {
                            Some((note, _)) => {
                                if let Some(entry) = self.markers.iter_mut().find(|e| {
                                    e.span == t.span && matches!(e.marker, SyntaxMarker::JsonOutputFormat { .. })
                                }) {
                                    if let SyntaxMarker::JsonOutputFormat { note: slot, .. } = &mut entry.marker {
                                        *slot = Some(note);
                                    }
                                } else {
                                    self.markers.push(SyntaxMarkerEntry {
                                        span: t.span,
                                        marker: SyntaxMarker::JsonOutputFormat {
                                            name: name.to_ascii_lowercase(),
                                            unique: false,
                                            note: Some(note),
                                        },
                                    });
                                }
                                quoted(OUTPUT_FORMAT_PLACEHOLDER, t)
                            }
                            None => t.clone(),
                        };
                        let mut call = vec![named, toks[i + 1].clone()];
                        call.extend(args);
                        call.push(toks[end].clone());
                        Some(call)
                    }
                    _ => None,
                };
                if let Some(replaced) = replaced {
                    out.extend(replaced);
                    i = end + 1;
                    continue;
                }
            }
            out.push(t.clone());
            i += 1;
        }
        Ok(out)
    }

    /// The `SQLJSON_PLACEHOLDER('<description>', args...)` call.
    fn call(&mut self, name: &TokenWithSpan, spec: Jsonb, args: Args) -> Result<Vec<TokenWithSpan>> {
        let text = pgarbor_types::json::io::format_jsonb(&spec)?;
        self.markers.push(SyntaxMarkerEntry { span: name.span, marker: SyntaxMarker::SqlJson });
        let mut out = vec![
            quoted(SQLJSON_PLACEHOLDER, name),
            synth(Token::LParen, name),
            synth(Token::SingleQuotedString(text), name),
        ];
        for a in args.list {
            out.push(synth(Token::Comma, name));
            out.extend(a);
        }
        out.push(synth(Token::RParen, name));
        Ok(out)
    }

    fn expr_arg(&self, args: &mut Args, expr: &[TokenWithSpan], near: &TokenWithSpan) -> Result<Jsonb> {
        if expr.is_empty() {
            return Err(self.error_at(PgError::syntax("syntax error at or near \")\"", None), near));
        }
        args.list.push(expr.to_vec());
        Ok(num_value(args.list.len() as u64 - 1))
    }

    fn type_arg(&self, args: &mut Args, ty: &[TokenWithSpan], near: &TokenWithSpan) -> Result<Jsonb> {
        let first = ty.first().unwrap_or(near);
        let mut cast = vec![keyword("CAST", first), synth(Token::LParen, first), keyword("NULL", first), keyword("AS", first)];
        cast.extend_from_slice(ty);
        cast.push(synth(Token::RParen, ty.last().unwrap_or(near)));
        self.expr_arg(args, &cast, near)
    }

    /// `[PASSING expr AS name, ...]`
    fn passing(&self, c: &mut Cursor, args: &mut Args, name: &TokenWithSpan) -> Result<Jsonb> {
        let mut list = Vec::new();
        if c.eat("PASSING") {
            loop {
                let expr = c.until(|c| c.is(0, "AS") || matches!(c.peek(), Some(Token::Comma)));
                if !c.eat("AS") {
                    return Err(self.near(c, name));
                }
                let var = match c.peek() {
                    Some(Token::Word(w)) if w.quote_style.is_some() => w.value.clone(),
                    Some(Token::Word(w)) => w.value.to_ascii_lowercase(),
                    _ => return Err(self.near(c, name)),
                };
                c.at += 1;
                let arg = self.expr_arg(args, expr, name)?;
                list.push(object(vec![("name", str_value(&var)), ("arg", arg)]));
                if !matches!(c.peek(), Some(Token::Comma)) {
                    break;
                }
                c.at += 1;
            }
        }
        Ok(Jsonb::Array(list))
    }

    /// `[WITHOUT|WITH [CONDITIONAL|UNCONDITIONAL] [ARRAY] WRAPPER] [KEEP|OMIT QUOTES [ON SCALAR STRING]]`
    fn wrapper_quotes(&self, c: &mut Cursor, name: &TokenWithSpan, pairs: &mut Vec<(&str, Jsonb)>) -> Result<bool> {
        let mut wrapper = None;
        if matches!(c.word(0).as_deref(), Some("WITH" | "WITHOUT")) {
            let with = c.is(0, "WITH");
            c.at += 1;
            let mut kind = if with { "uncond" } else { "none" };
            if with && c.eat("CONDITIONAL") {
                kind = "cond";
            } else if with {
                c.eat("UNCONDITIONAL");
            }
            c.eat("ARRAY");
            if !c.eat("WRAPPER") {
                return Err(self.near(c, name));
            }
            wrapper = Some(kind);
        }
        let mut quotes = None;
        if matches!(c.word(0).as_deref(), Some("KEEP" | "OMIT")) {
            let keep = c.is(0, "KEEP");
            c.at += 1;
            if !c.eat("QUOTES") {
                return Err(self.near(c, name));
            }
            if c.eat("ON") && !(c.eat("SCALAR") && c.eat("STRING")) {
                return Err(self.near(c, name));
            }
            quotes = Some(if keep { "keep" } else { "omit" });
        }
        let conflict = quotes == Some("omit") && matches!(wrapper, Some("cond" | "uncond"));
        if let Some(w) = wrapper {
            pairs.push(("wrapper", str_value(w)));
        }
        if let Some(q) = quotes {
            pairs.push(("quotes", str_value(q)));
        }
        Ok(conflict)
    }

    /// `[behavior ON EMPTY] [behavior ON ERROR]`, pushed as `empty` / `error`.
    /// An `EXISTS` column has only an `ON ERROR` clause (PG `json_exists_error_clause_opt`): any behavior
    /// may be written there, and the binder refuses the ones that EXISTS columns do not allow.
    fn behaviors(&self, c: &mut Cursor, args: &mut Args, name: &TokenWithSpan, pairs: &mut Vec<(&str, Jsonb)>, exists: bool) -> Result<()> {
        let mut seen: Option<&str> = None;
        while matches!(c.word(0).as_deref(), Some("ERROR" | "NULL" | "TRUE" | "FALSE" | "UNKNOWN" | "EMPTY" | "DEFAULT")) {
            let start = &c.toks[c.at];
            let first = c.word(0).unwrap_or_default();
            c.at += 1;
            let mut expr = None;
            let behavior = match first.as_str() {
                "EMPTY" if c.eat("OBJECT") => "empty_object",
                "EMPTY" if c.eat("ARRAY") => "empty_array",
                "EMPTY" => "empty",
                "DEFAULT" => {
                    let e = c.until(|c| behavior_target(c, 0));
                    expr = Some(self.expr_arg(args, e, name)?);
                    "default"
                }
                "ERROR" => "error",
                "NULL" => "null",
                "TRUE" => "true",
                "FALSE" => "false",
                _ => "unknown",
            };
            if !c.eat("ON") {
                return Err(self.near(c, name));
            }
            let target = if exists {
                if c.eat("ERROR") {
                    "error"
                } else {
                    return Err(self.near(c, name));
                }
            } else if seen.is_none() && c.eat("EMPTY") {
                "empty"
            } else if seen != Some("error") && c.eat("ERROR") {
                "error"
            } else {
                return Err(self.near(c, name));
            };
            seen = Some(target);
            let mut b = vec![("b", str_value(behavior)), ("at", num_value(u64::from(self.position(start))))];
            if let Some(e) = expr {
                b.push(("arg", e));
            }
            pairs.push((target, object(b)));
        }
        Ok(())
    }

    /// `JSON_VALUE | JSON_QUERY | JSON_EXISTS (context, path [clauses])`
    fn query_function(&mut self, func: &str, name: &TokenWithSpan, inner: &[TokenWithSpan]) -> Result<Vec<TokenWithSpan>> {
        let mut c = Cursor { toks: inner, at: 0 };
        let mut args = Args::default();
        let context = c.until(|c| matches!(c.peek(), Some(Token::Comma)) || (c.is(0, "FORMAT") && c.is(1, "JSON")));
        eat_format(&mut c);
        if !matches!(c.peek(), Some(Token::Comma)) {
            return Err(self.near(&c, name));
        }
        c.at += 1;
        let path = c.until(starts_clause);
        let mut pairs = vec![("fn", str_value(func)), ("at", num_value(u64::from(self.position(name))))];
        pairs.push(("context", self.expr_arg(&mut args, context, name)?));
        pairs.push(("path", self.expr_arg(&mut args, path, name)?));
        pairs.push(("passing", self.passing(&mut c, &mut args, name)?));
        if func != "JSON_EXISTS" && c.eat("RETURNING") {
            let ty = c.until(starts_clause);
            pairs.push(("returning", self.type_arg(&mut args, ty, name)?));
            if let Some((_, format)) = self.format_note(&mut c)? {
                pairs.push(("format", Jsonb::Bool(true)));
                pairs.push(("format_at", num_value(u64::from(self.position(&format)))));
            }
        }
        if func == "JSON_QUERY" && self.wrapper_quotes(&mut c, name, &mut pairs)? {
            let e = PgError::syntax("SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used", None);
            return Err(self.error_at(e, name));
        }
        self.behaviors(&mut c, &mut args, name, &mut pairs, false)?;
        if !c.done() {
            return Err(self.near(&c, name));
        }
        let call = self.call(name, object(pairs), args)?;
        Ok(call)
    }

    fn table(&mut self, name: &TokenWithSpan, inner: &[TokenWithSpan]) -> Result<Vec<TokenWithSpan>> {
        let mut c = Cursor { toks: inner, at: 0 };
        let mut args = Args::default();
        let context = c.until(|c| matches!(c.peek(), Some(Token::Comma)) || (c.is(0, "FORMAT") && c.is(1, "JSON")));
        eat_format(&mut c);
        if !matches!(c.peek(), Some(Token::Comma)) {
            return Err(self.near(&c, name));
        }
        c.at += 1;
        let path = c.until(|c| matches!(c.word(0).as_deref(), Some("AS" | "PASSING" | "COLUMNS")));
        let mut pairs = vec![("fn", str_value("JSON_TABLE")), ("at", num_value(u64::from(self.position(name))))];
        pairs.push(("context", self.expr_arg(&mut args, context, name)?));
        pairs.push(("path", self.path_constant(path, name)?));
        if c.eat("AS") {
            pairs.push(("pathname_at", num_value(u64::from(self.name_position(&c)))));
            pairs.push(("pathname", str_value(&self.identifier(&mut c, name)?)));
        }
        pairs.push(("passing", self.passing(&mut c, &mut args, name)?));
        if !c.is(0, "COLUMNS") {
            return Err(self.near(&c, name));
        }
        c.at += 1;
        pairs.push(("columns", self.columns(&mut c, &mut args, name)?));
        let error_at = c.at;
        let mut tail = Vec::new();
        if !c.done() {
            self.behaviors(&mut c, &mut args, name, &mut tail, false).map_err(|e| self.top_level_error(e, inner, error_at))?;
        }
        if let Some((_, b)) = tail.iter().find(|(k, _)| *k == "error") {
            let ok = matches!(b.get_key("b"), Some(Jsonb::String(s)) if matches!(s.as_str(), "empty" | "empty_array" | "error"));
            if !ok {
                return Err(self.top_level_error(PgError::syntax("", None), inner, error_at));
            }
        }
        if !c.done() || tail.iter().any(|(k, _)| *k == "empty") {
            return Err(self.near(&c, name));
        }
        pairs.extend(tail);
        self.call(name, object(pairs), args)
    }

    fn top_level_error(&self, e: PgError, inner: &[TokenWithSpan], at: usize) -> PgError {
        let has_on_error = inner[at.min(inner.len())..].windows(2).any(|w| word(&w[0]).as_deref() == Some("ON") && word(&w[1]).as_deref() == Some("ERROR"));
        match inner.get(at) {
            Some(t) if has_on_error => self.error_at(
                PgError::syntax("invalid ON ERROR behavior", None)
                    .with_detail("Only EMPTY [ ARRAY ] or ERROR is allowed in the top-level ON ERROR clause."),
                t,
            ),
            _ => e,
        }
    }

    fn path_constant(&self, path: &[TokenWithSpan], name: &TokenWithSpan) -> Result<Jsonb> {
        match path {
            [TokenWithSpan { token: Token::SingleQuotedString(s), span }] => {
                let at = self.src.char_pos(span.start).unwrap_or(0);
                Ok(object(vec![("text", str_value(s)), ("at", num_value(u64::from(at)))]))
            }
            _ => Err(self.error_at(
                PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "only string constants are supported in JSON_TABLE path specification"),
                path.first().unwrap_or(name),
            )),
        }
    }

    fn identifier(&self, c: &mut Cursor, name: &TokenWithSpan) -> Result<String> {
        let id = match c.peek() {
            Some(Token::Word(w)) if w.quote_style.is_some() => w.value.clone(),
            Some(Token::Word(w)) => w.value.to_ascii_lowercase(),
            _ => return Err(self.near(c, name)),
        };
        c.at += 1;
        Ok(id)
    }

    /// `( column, ... )` of `COLUMNS`.
    fn columns(&self, c: &mut Cursor, args: &mut Args, name: &TokenWithSpan) -> Result<Jsonb> {
        let Some(end) = matches!(c.peek(), Some(Token::LParen)).then(|| close_of(c.toks, c.at)).flatten() else {
            return Err(self.near(c, name));
        };
        let body = &c.toks[c.at + 1..end];
        // An empty column list is a syntax error at its closing parenthesis, as the grammar reports it.
        if body.is_empty() {
            let close = c.toks.get(end).unwrap_or(name);
            return Err(self.error_at(PgError::syntax("syntax error at or near \")\"", None), close));
        }
        c.at = end + 1;
        let mut list = Vec::new();
        let mut ordinality = false;
        for item in split_commas(body) {
            let mut c = Cursor { toks: item, at: 0 };
            let first = item.first().unwrap_or(name);
            let column = if c.is(0, "NESTED") && !item.get(1).map(|t| &t.token).is_none() && (c.is(1, "PATH") || matches!(item.get(1).map(|t| &t.token), Some(Token::SingleQuotedString(_)))) {
                c.at += 1;
                c.eat("PATH");
                let path = c.until(|c| matches!(c.word(0).as_deref(), Some("AS" | "COLUMNS")));
                let mut pairs = vec![("k", str_value("nested")), ("path", self.path_constant(path, name)?)];
                if c.eat("AS") {
                    pairs.push(("pathname_at", num_value(u64::from(self.name_position(&c)))));
                    pairs.push(("pathname", str_value(&self.identifier(&mut c, name)?)));
                }
                if !c.eat("COLUMNS") {
                    return Err(self.near(&c, name));
                }
                pairs.push(("columns", self.columns(&mut c, args, name)?));
                object(pairs)
            } else {
                let column = self.identifier(&mut c, name)?;
                let mut pairs = vec![("name", str_value(&column)), ("at", num_value(u64::from(self.position(first))))];
                if c.is(0, "FOR") && c.is(1, "ORDINALITY") {
                    c.at += 2;
                    if ordinality {
                        return Err(self.error_at(PgError::syntax("only one FOR ORDINALITY column is allowed", None), first));
                    }
                    ordinality = true;
                    pairs.push(("k", str_value("ordinality")));
                } else {
                    let ty = c.until(|c| starts_clause(c) || matches!(c.word(0).as_deref(), Some("PATH" | "EXISTS")));
                    pairs.push(("type", self.type_arg(args, ty, name)?));
                    let exists = c.eat("EXISTS");
                    let format = !exists && eat_format(&mut c);
                    if c.eat("PATH") {
                        let path = c.until(starts_clause);
                        pairs.push(("path", self.path_constant(path, name)?));
                    }
                    let conflict = !exists && self.wrapper_quotes(&mut c, name, &mut pairs)?;
                    if conflict {
                        let e = PgError::syntax("SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used", None);
                        return Err(self.error_at(e, first));
                    }
                    self.behaviors(&mut c, args, name, &mut pairs, exists)?;
                    pairs.push(("k", str_value(if exists { "exists" } else { "column" })));
                    pairs.push(("format", Jsonb::Bool(format)));
                }
                object(pairs)
            };
            if !c.done() {
                return Err(self.near(&c, name));
            }
            list.push(column);
        }
        if list.is_empty() {
            return Err(self.near(c, name));
        }
        if matches!(body.last().map(|t| &t.token), Some(Token::Comma)) {
            return Err(self.near(&Cursor { toks: c.toks, at: end }, name));
        }
        Ok(Jsonb::Array(list))
    }

    /// `JSON_ARRAY(query [FORMAT JSON] [RETURNING type [FORMAT JSON]])`
    fn array_query(&mut self, name: &TokenWithSpan, inner: &[TokenWithSpan]) -> Result<Vec<TokenWithSpan>> {
        let mut c = Cursor { toks: inner, at: 0 };
        let query = c.until(|c| is_clause_word(c.toks, c.at, "RETURNING") || (c.is(0, "FORMAT") && c.is(1, "JSON")));
        self.format_note(&mut c)?;
        let clauses = c.toks.get(c.at..).unwrap_or_default();
        if c.eat("RETURNING") {
            c.until(|c| c.is(0, "FORMAT") && c.is(1, "JSON"));
            self.format_note(&mut c)?;
        }
        if !c.done() {
            return Err(self.near(&c, name));
        }
        let word = |w: &str| quoted(w, name);
        let punct = |t: Token| synth(t, name);
        // `(SELECT JSON_ARRAYAGG(q.a ...) FROM (query) AS q (a))`
        let mut call = vec![keyword("JSON_ARRAYAGG", name), punct(Token::LParen), word("q"), punct(Token::Period), word("a")];
        call.extend_from_slice(clauses);
        call.push(punct(Token::RParen));
        let (args_of_call, output) = self.format_values(&call[2..call.len() - 1], false)?;
        if let Some((note, fmt_tok)) = output {
            // Use the `FORMAT` keyword token's span so it never collides with the enclosing `JSON_ARRAY` span.
            self.markers.push(SyntaxMarkerEntry {
                span: fmt_tok.span,
                marker: SyntaxMarker::JsonOutputFormat {
                    name: "json_arrayagg".to_string(),
                    unique: false,
                    note: Some(note),
                },
            });
            call[0] = quoted(OUTPUT_FORMAT_PLACEHOLDER, &fmt_tok);
        }
        call.splice(2..call.len() - 1, args_of_call);
        let mut aggregate = vec![punct(Token::LParen), keyword("SELECT", name)];
        aggregate.extend(call);
        aggregate.extend([keyword("FROM", name), punct(Token::LParen)]);
        aggregate.extend_from_slice(query);
        aggregate.extend([punct(Token::RParen), keyword("AS", name), one_column_alias("q", name), punct(Token::LParen), word("a")]);
        aggregate.extend([punct(Token::RParen), punct(Token::RParen)]);

        let mut args = Args::default();
        let mut pairs = vec![("fn", str_value("JSON_ARRAY_QUERY")), ("at", num_value(u64::from(self.position(name))))];
        pairs.push(("aggregate", self.expr_arg(&mut args, &aggregate, name)?));
        self.call(name, object(pairs), args)
    }

    /// `JSON(x [FORMAT JSON] [WITH|WITHOUT UNIQUE [KEYS]])`; `None` leaves a plain `json(x)` alone.
    fn constructor(&mut self, name: &TokenWithSpan, inner: &[TokenWithSpan]) -> Result<Option<Vec<TokenWithSpan>>> {
        let mut c = Cursor { toks: inner, at: 0 };
        let clause = |c: &Cursor| (c.is(0, "FORMAT") && c.is(1, "JSON")) || (matches!(c.word(0).as_deref(), Some("WITH" | "WITHOUT")) && c.is(1, "UNIQUE"));
        let value = c.until(clause);
        if c.done() {
            return Ok(None);
        }
        let format = self.format_note(&mut c)?;
        let mut unique = false;
        if matches!(c.word(0).as_deref(), Some("WITH" | "WITHOUT")) && c.is(1, "UNIQUE") {
            unique = c.is(0, "WITH");
            c.at += 2;
            c.eat("KEYS");
        }
        if !c.done() {
            return Err(self.near(&c, name));
        }
        let mut out = if unique {
            self.markers.push(SyntaxMarkerEntry { span: name.span, marker: SyntaxMarker::JsonCtorUnique });
            vec![quoted(JSON_CTOR_UNIQUE_PLACEHOLDER, name)]
        } else {
            vec![name.clone()]
        };
        out.push(synth(Token::LParen, name));
        match format {
            Some((note, t)) => out.extend(value_format(value.to_vec(), note, &t, self.markers)),
            None => out.extend_from_slice(value),
        }
        out.push(synth(Token::RParen, name));
        Ok(Some(out))
    }
}
