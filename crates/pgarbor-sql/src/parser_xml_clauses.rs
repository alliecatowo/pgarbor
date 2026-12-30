//! Clause and operand parsing helpers for [`super::Rewriter`].

use pgarbor_common::{PgError, Result};
use sqlparser::tokenizer::{Token, TokenWithSpan};

use super::{closing, keyword, label, quoted, split_commas, synth, top_level, word, Call, Rewriter};

impl Rewriter<'_> {
    /// Does this prefix form one complete expression, ending before the next XMLTABLE option?
    fn complete_expr(&self, toks: &[TokenWithSpan], close: &TokenWithSpan) -> bool {
        let Ok(mut expanded) = self.expr(toks, close) else { return false };
        expanded.push(synth(Token::EOF, close));
        let dialect = sqlparser::dialect::PostgreSqlDialect {};
        let Ok(mut parser) = crate::nesting::parser(&dialect, expanded) else { return false };
        parser.parse_expr().is_ok() && parser.peek_token().token == Token::EOF
    }

    /// The position of the clause keyword `name`. A column may be spelled like it (`d.passing`), so
    /// it is the first such word that follows a complete operand.
    fn clause(name: &str, toks: &[TokenWithSpan], operand: &dyn Fn(&[TokenWithSpan]) -> bool) -> Option<usize> {
        let found = top_level(toks, |t| word(t).as_deref() == Some(name));
        found.iter().copied().find(|&k| operand(&toks[..k])).or_else(|| found.first().copied())
    }

    /// `a_expr [AS ColLabel]`; an absent label is recorded as empty.
    pub(super) fn labelled(&self, part: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let mut expr = part;
        let mut name = String::new();
        if let [head @ .., kw, last] = part
            && word(kw).as_deref() == Some("AS") {
                name = label(last).ok_or_else(|| self.syntax(last))?;
                expr = head;
            }
        call.spec.push(name);
        call.args.push(self.expr(expr, close)?);
        Ok(())
    }

    /// `NAME ColLabel`.
    pub(super) fn name_clause(&self, part: &[TokenWithSpan], close: &TokenWithSpan) -> Result<String> {
        match part {
            [kw, name] if word(kw).as_deref() == Some("NAME") => label(name).ok_or_else(|| self.syntax(name)),
            [kw, _, extra, ..] if word(kw).as_deref() == Some("NAME") => Err(self.syntax(extra)),
            [first, ..] => Err(self.syntax(first)),
            [] => Err(self.syntax(close)),
        }
    }

    pub(super) fn document_or_content(&self, body: &[TokenWithSpan], close: &TokenWithSpan) -> Result<String> {
        let first = body.first().ok_or_else(|| self.syntax(close))?;
        match word(first).as_deref() {
            Some("DOCUMENT") => Ok("document".to_string()),
            Some("CONTENT") => Ok("content".to_string()),
            _ => Err(self.syntax(first)),
        }
    }

    /// `NAME ColLabel [, XMLATTRIBUTES(attr, ..)] [, a_expr, ..]`. The spec holds the element name, the
    /// number of attributes and their labels.
    pub(super) fn element(&self, body: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let parts = split_commas(body);
        call.spec.push(self.name_clause(parts[0], close)?);
        let mut rest = &parts[1..];
        let mut attributes = Call { spec: Vec::new(), args: Vec::new() };
        if let Some((first, others)) = rest.split_first() {
            let is_attributes = first.first().and_then(word).as_deref() == Some("XMLATTRIBUTES")
                && first.get(1).is_some_and(|t| t.token == Token::LParen)
                && closing(first, 1) == Some(first.len() - 1);
            if is_attributes {
                for part in split_commas(&first[2..first.len() - 1]) {
                    self.labelled(part, close, &mut attributes)?;
                }
                rest = others;
            }
        }
        call.spec.push(attributes.spec.len().to_string());
        call.spec.append(&mut attributes.spec);
        call.args.append(&mut attributes.args);
        for part in rest {
            call.args.push(self.expr(part, close)?);
        }
        Ok(())
    }

    /// `a_expr, VERSION (a_expr | NO VALUE) [, STANDALONE (YES | NO | NO VALUE)]`.
    pub(super) fn root(&self, body: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let parts = split_commas(body);
        let (value, version, standalone) = match parts.as_slice() {
            [v, ver] => (*v, *ver, None),
            [v, ver, s] => (*v, *ver, Some(*s)),
            _ => return Err(self.syntax(close)),
        };
        call.args.push(self.expr(value, close)?);
        let Some((kw, version)) = version.split_first() else { return Err(self.syntax(close)) };
        if word(kw).as_deref() != Some("VERSION") {
            return Err(self.syntax(kw));
        }
        let words = |toks: &[TokenWithSpan]| toks.iter().map(word).collect::<Option<Vec<_>>>().map(|w| w.join(" "));
        if let [no, value, extra, ..] = version
            && word(no).as_deref() == Some("NO") && word(value).as_deref() == Some("VALUE") {
                return Err(self.syntax(extra));
            }
        if words(version).as_deref() != Some("NO VALUE") {
            call.args.push(self.expr(version, close)?);
        }
        let mode = match standalone {
            None => "omitted",
            Some(s) => match words(s).as_deref() {
                Some("STANDALONE YES") => "yes",
                Some("STANDALONE NO") => "no",
                Some("STANDALONE NO VALUE") => "novalue",
                _ => return Err(self.syntax(s.first().unwrap_or(close))),
            },
        };
        call.spec.push(mode.to_string());
        Ok(())
    }

    /// `[XMLNAMESPACES(..),] c_expr PASSING .. COLUMNS column, ..`. The spec holds the number of
    /// namespaces and their names, then per column its name and option letters; the arguments are the
    /// namespace URIs, the row path, the document and per column a typed NULL, path and default.
    pub(super) fn table(&self, body: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let row_ends = |prefix: &[TokenWithSpan]| {
            split_commas(prefix).last().is_some_and(|row| self.complete_expr(row, close))
        };
        let passing = Self::clause("PASSING", body, &row_ends).ok_or_else(|| self.syntax(close))?;
        let head = split_commas(&body[..passing]);
        let (namespaces, row) = match head.as_slice() {
            [row] => (None, *row),
            [ns, row] => (Some(*ns), *row),
            _ => return Err(self.syntax(close)),
        };
        let mut names = Vec::new();
        if let Some(ns) = namespaces {
            let wrapped = ns.first().and_then(word).as_deref() == Some("XMLNAMESPACES")
                && ns.get(1).is_some_and(|t| t.token == Token::LParen)
                && closing(ns, 1) == Some(ns.len() - 1);
            if !wrapped {
                return Err(self.syntax(ns.first().unwrap_or(close)));
            }
            for part in split_commas(&ns[2..ns.len() - 1]) {
                if part.first().and_then(word).as_deref() == Some("DEFAULT") {
                    names.push(String::new());
                    call.args.push(self.expr(&part[1..], close)?);
                } else {
                    let mut named = Call { spec: Vec::new(), args: Vec::new() };
                    self.labelled(part, close, &mut named)?;
                    if named.spec.iter().any(String::is_empty) {
                        return Err(self.syntax(close));
                    }
                    names.append(&mut named.spec);
                    call.args.append(&mut named.args);
                }
            }
        }
        call.spec.push(names.len().to_string());
        call.spec.append(&mut names);
        call.args.push(self.operand(row, close)?);
        let rest = &body[passing + 1..];
        let mechanism = |toks: &[TokenWithSpan]| {
            matches!(toks, [by, how] if word(by).as_deref() == Some("BY")
                && matches!(word(how).as_deref(), Some("REF" | "VALUE")))
        };
        fn strip<'t>(mut document: &'t [TokenWithSpan], mechanism: &dyn Fn(&[TokenWithSpan]) -> bool) -> &'t [TokenWithSpan] {
            if document.len() > 2 && mechanism(&document[..2]) {
                document = &document[2..];
            }
            if document.len() > 2 && mechanism(&document[document.len() - 2..]) {
                document = &document[..document.len() - 2];
            }
            document
        }
        let document_ends = |prefix: &[TokenWithSpan]| self.complete_expr(strip(prefix, &mechanism), close);
        let columns = Self::clause("COLUMNS", rest, &document_ends).ok_or_else(|| self.syntax(close))?;
        call.args.push(self.operand(strip(&rest[..columns], &mechanism), close)?);
        for column in split_commas(&rest[columns + 1..]) {
            self.table_column(column, close, call)?;
        }
        Ok(())
    }

    /// `name FOR ORDINALITY` or `name type [PATH e] [DEFAULT e] [NOT NULL | NULL]`.
    fn table_column(&self, column: &[TokenWithSpan], close: &TokenWithSpan, call: &mut Call) -> Result<()> {
        let Some((first, rest)) = column.split_first() else { return Err(self.syntax(close)) };
        call.spec.push(label(first).ok_or_else(|| self.syntax(first))?);
        if rest.iter().filter_map(word).collect::<Vec<_>>() == ["FOR", "ORDINALITY"] && rest.len() == 2 {
            let position = self.src.char_pos(first.span.start).map_or_else(String::new, |p| p.to_string());
            call.spec.push(format!("o{position}"));
            return Ok(());
        }
        let is_option = |t: &TokenWithSpan| matches!(word(t).as_deref(), Some("PATH" | "DEFAULT" | "NOT" | "NULL"));
        let mut candidates = top_level(rest, is_option);
        // The grammar is `name type options`, so a leading `path`, which is not reserved, names the
        // built-in type rather than the option. So does any word qualified by a preceding period.
        candidates.retain(|&n| match n.checked_sub(1) {
            Some(before) => rest[before].token != Token::Period,
            None => word(&rest[n]).as_deref() != Some("PATH"),
        });
        // The type ends at the first option. Each expression option consumes a complete expression,
        // including a NULL literal or a CASE expression, before the next option starts.
        let mut starts = Vec::new();
        let mut at = candidates.first().copied();
        while let Some(start) = at {
            starts.push(start);
            let option = word(&rest[start]);
            if matches!(option.as_deref(), Some("PATH" | "DEFAULT")) {
                at = None;
                for next in candidates.iter().copied().filter(|&n| n > start + 1) {
                    if self.complete_expr(&rest[start + 1..next], close) {
                        at = Some(next);
                        break;
                    }
                }
            } else {
                let after = if option.as_deref() == Some("NOT") { start + 2 } else { start + 1 };
                at = candidates.iter().copied().find(|&n| n >= after);
            }
        }
        // PG `xmltable_column_option_el`: an option written as an identifier is refused by name.
        if let Some(t) = rest.iter().find(|t| word(t).as_deref() == Some("__PG__IS_NOT_NULL")) {
            let e = PgError::syntax("option name \"__pg__is_not_null\" cannot be used in XMLTABLE", None);
            return Err(match self.src.char_pos(t.span.start) {
                Some(p) => e.with_position(p),
                None => e,
            });
        }
        let type_end = starts.first().copied().unwrap_or(rest.len());
        if type_end == 0 {
            return Err(self.syntax(rest.first().unwrap_or(close)));
        }
        let mut null = vec![keyword("CAST", first), synth(Token::LParen, first), keyword("NULL", first)];
        null.push(keyword("AS", first));
        null.extend_from_slice(&rest[..type_end]);
        null.push(synth(Token::RParen, first));
        call.args.push(null);
        let (mut path, mut default, mut nullability) = (None, None, None);
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(rest.len());
            let operand = &rest[start + 1..end];
            let option = word(&rest[start]).unwrap_or_default();
            let repeated = match option.as_str() {
                "PATH" => path.replace(operand).is_some(),
                "DEFAULT" => default.replace(operand).is_some(),
                "NULL" if operand.is_empty() => nullability.replace(false).is_some(),
                "NOT" if operand.len() == 1 && word(&operand[0]).as_deref() == Some("NULL") => {
                    nullability.replace(true).is_some()
                }
                _ => return Err(self.syntax(&rest[start])),
            };
            if repeated {
                return Err(self.syntax(&rest[start]));
            }
        }
        let mut letters = String::new();
        if nullability == Some(true) {
            letters.push('n');
        }
        if let Some(path) = path {
            letters.push('p');
            call.args.push(self.expr(path, close)?);
        }
        if let Some(default) = default {
            letters.push('d');
            call.args.push(self.expr(default, close)?);
        }
        call.spec.push(letters);
        Ok(())
    }

    /// `c_expr PASSING [BY {REF|VALUE}] c_expr [BY {REF|VALUE}]` -> `"xmlexists"(path, document)`.
    pub(super) fn exists(
        &self,
        head: &TokenWithSpan,
        close: &TokenWithSpan,
        body: &[TokenWithSpan],
        out: &mut Vec<TokenWithSpan>,
    ) -> Result<()> {
        let path = |prefix: &[TokenWithSpan]| self.complete_expr(prefix, close);
        let passing = Self::clause("PASSING", body, &path).ok_or_else(|| self.syntax(close))?;
        let mechanism = |toks: &[TokenWithSpan]| {
            matches!(toks, [by, how] if word(by).as_deref() == Some("BY")
                && matches!(word(how).as_deref(), Some("REF" | "VALUE")))
        };
        let mut document = &body[passing + 1..];
        if document.len() > 2 && mechanism(&document[..2]) {
            document = &document[2..];
        }
        if document.len() > 2 && mechanism(&document[document.len() - 2..]) {
            document = &document[..document.len() - 2];
        }
        out.push(quoted("pg_catalog", head));
        out.push(synth(Token::Period, head));
        out.push(quoted("xmlexists", head));
        out.push(synth(Token::LParen, head));
        out.extend(self.operand(&body[..passing], close)?);
        out.push(synth(Token::Comma, head));
        out.extend(self.operand(document, close)?);
        out.push(synth(Token::RParen, close));
        Ok(())
    }
}
