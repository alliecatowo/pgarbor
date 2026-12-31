//! Parsing for `ALTER [FOREIGN] TABLE` when at least one action is standalone `OPTIONS (...)`
//! or `ALTER [COLUMN] col OPTIONS (...)`.
//!
//! Pure `OPTIONS` statements keep returning [`ForeignStmt::TableOptions`]. Mixed statements
//! combining `OPTIONS` actions with other `ALTER TABLE` actions (including `ADD COLUMN c t OPTIONS (...)`)
//! parse the non-`OPTIONS` actions via `crate::parser::parse_one` and return [`ForeignStmt::TableMixed`]
//! with `slots` preserving the exact interleaved written order.

use pgarbor_catalog::ddl::foreign::OptionAction;
use pgarbor_common::{PgError, Result};
use sqlparser::ast::{Ident, ObjectName, ObjectNamePart, Statement};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::ext_stmt::{ForeignStmt, OptionElem};
use crate::parser::Parsed;
use crate::parser_extra::fail_at_token;
use crate::source::SourceMap;

type OptSlot = (Option<Ident>, Vec<OptionElem>);

fn is_kw(tok: &TokenWithSpan, kw: &str) -> bool {
    matches!(&tok.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw))
}

fn sconst(tok: &TokenWithSpan) -> Option<String> {
    match &tok.token {
        Token::SingleQuotedString(s) | Token::EscapedStringLiteral(s) | Token::UnicodeStringLiteral(s) => {
            Some(s.clone())
        }
        Token::DollarQuotedString(d) => Some(d.value.clone()),
        _ => None,
    }
}

fn slice_text<'a>(src: &'a SourceMap, first: &TokenWithSpan, last: &TokenWithSpan) -> Result<&'a str> {
    let start = src
        .byte_offset(first.span.start)
        .ok_or_else(|| PgError::internal("missing start offset for ALTER TABLE slice"))?;
    let end = src
        .byte_offset(last.span.end)
        .ok_or_else(|| PgError::internal("missing end offset for ALTER TABLE slice"))?;
    Ok(src.slice(start, end))
}

fn word_ident(tok: &TokenWithSpan) -> Option<Ident> {
    match &tok.token {
        Token::Word(w) => Some(Ident { value: w.value.clone(), quote_style: w.quote_style, span: tok.span }),
        _ => None,
    }
}

/// Split `sig[first..]` on top-level commas (outside parens/brackets), rejecting empty items.
fn split_actions(tokens: &[TokenWithSpan], sig: &[usize], first: usize, eof: &TokenWithSpan, src: &SourceMap) -> Result<Vec<(usize, usize)>> {
    let mut out = Vec::new();
    let mut start = first;
    let mut depth = 0i32;
    for (k, &idx) in sig.iter().enumerate().skip(first) {
        match &tokens[idx].token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth -= 1,
            Token::Comma if depth == 0 => {
                if start == k {
                    return Err(fail_at_token(&tokens[idx], src));
                }
                out.push((start, k));
                start = k + 1;
            }
            _ => {}
        }
    }
    if start >= sig.len() {
        return Err(fail_at_token(eof, src));
    }
    out.push((start, sig.len()));
    Ok(out)
}

/// Parse `OPTIONS ([ADD | SET | DROP] name ['value'], ...)` covering `slice` starting at `OPTIONS`.
fn parse_alter_options(tokens: &[TokenWithSpan], slice: &[usize], src: &SourceMap) -> Result<Vec<OptionElem>> {
    if slice.len() < 3 {
        let last = slice.last().map_or(&tokens[tokens.len() - 1], |&i| &tokens[i]);
        return Err(fail_at_token(last, src));
    }
    let inner = &slice[2..slice.len() - 1];
    let close = &tokens[slice[slice.len() - 1]];
    if inner.is_empty() {
        return Err(fail_at_token(close, src));
    }
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    for (i, &idx) in inner.iter().enumerate() {
        match &tokens[idx].token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth -= 1,
            Token::Comma if depth == 0 => {
                if start == i {
                    return Err(fail_at_token(&tokens[idx], src));
                }
                items.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start >= inner.len() {
        return Err(fail_at_token(close, src));
    }
    items.push(&inner[start..]);

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let first = word_ident(&tokens[item[0]]).ok_or_else(|| fail_at_token(&tokens[item[0]], src))?;
        if item.len() == 2
            && let Some(value) = sconst(&tokens[item[1]])
        {
            out.push(OptionElem { action: OptionAction::Add, name: first, value });
            continue;
        }
        let action = if first.quote_style.is_some() {
            let err_tok = item.get(1).map_or(close, |&i| &tokens[i]);
            return Err(fail_at_token(err_tok, src));
        } else {
            match first.value.to_ascii_uppercase().as_str() {
                "ADD" => OptionAction::Add,
                "SET" => OptionAction::Set,
                "DROP" => OptionAction::Drop,
                _ => {
                    let err_tok = item.get(1).map_or(close, |&i| &tokens[i]);
                    return Err(fail_at_token(err_tok, src));
                }
            }
        };
        let Some(&name_idx) = item.get(1) else { return Err(fail_at_token(close, src)) };
        let name = word_ident(&tokens[name_idx]).ok_or_else(|| fail_at_token(&tokens[name_idx], src))?;
        let value = if action == OptionAction::Drop {
            if item.len() > 2 {
                return Err(fail_at_token(&tokens[item[2]], src));
            }
            String::new()
        } else {
            let Some(&val_idx) = item.get(2) else { return Err(fail_at_token(close, src)) };
            let val = sconst(&tokens[val_idx]).ok_or_else(|| fail_at_token(&tokens[val_idx], src))?;
            if item.len() > 3 {
                return Err(fail_at_token(&tokens[item[3]], src));
            }
            val
        };
        out.push(OptionElem { action, name, value });
    }
    Ok(out)
}

/// If `slice` is a standalone `OPTIONS (...)` or `ALTER [COLUMN] col OPTIONS (...)`, parse it.
fn try_parse_opt_action(tokens: &[TokenWithSpan], slice: &[usize], src: &SourceMap) -> Result<Option<OptSlot>> {
    let at = |i: usize| slice.get(i).map(|&idx| &tokens[idx]);
    let (col, opt_pos) = if at(0).is_some_and(|t| is_kw(t, "OPTIONS"))
        && at(1).is_some_and(|t| t.token == Token::LParen)
    {
        (None, 0)
    } else if at(0).is_some_and(|t| is_kw(t, "ALTER")) {
        if at(1).is_some_and(|t| is_kw(t, "COLUMN"))
            && at(2).and_then(word_ident).is_some()
            && at(3).is_some_and(|t| is_kw(t, "OPTIONS"))
            && at(4).is_some_and(|t| t.token == Token::LParen)
        {
            (at(2).and_then(word_ident), 3)
        } else if !at(1).is_some_and(|t| is_kw(t, "COLUMN"))
            && at(1).and_then(word_ident).is_some()
            && at(2).is_some_and(|t| is_kw(t, "OPTIONS"))
            && at(3).is_some_and(|t| t.token == Token::LParen)
        {
            (at(1).and_then(word_ident), 2)
        } else {
            return Ok(None);
        }
    } else {
        return Ok(None);
    };
    let mut depth = 0i32;
    let mut close = None;
    for (i, &idx) in slice.iter().enumerate().skip(opt_pos + 1) {
        match &tokens[idx].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close_pos) = close else {
        let last = slice.last().map_or(&tokens[tokens.len() - 1], |&i| &tokens[i]);
        return Err(fail_at_token(last, src));
    };
    if close_pos + 1 != slice.len() {
        return Err(fail_at_token(&tokens[slice[close_pos + 1]], src));
    }
    let options = parse_alter_options(tokens, &slice[opt_pos..], src)?;
    Ok(Some((col, options)))
}

fn parse_header(tokens: &[TokenWithSpan], sig: &[usize], foreign: bool, first: usize, src: &SourceMap) -> Result<(bool, ObjectName)> {
    let mut k = if foreign { 3 } else { 2 };
    let if_exists = k + 1 < first && is_kw(&tokens[sig[k]], "IF") && is_kw(&tokens[sig[k + 1]], "EXISTS");
    if if_exists {
        k += 2;
    }
    let saw_only = k < first && is_kw(&tokens[sig[k]], "ONLY");
    if saw_only {
        k += 1;
    }
    let saw_lparen = k < first && tokens[sig[k]].token == Token::LParen;
    if saw_lparen {
        if !saw_only {
            return Err(fail_at_token(&tokens[sig[k]], src));
        }
        k += 1;
    }
    let mut parts = Vec::new();
    while k < first {
        let tok = &tokens[sig[k]];
        let id = word_ident(tok).ok_or_else(|| fail_at_token(tok, src))?;
        parts.push(ObjectNamePart::Identifier(id));
        k += 1;
        if k < first && tokens[sig[k]].token == Token::Period {
            k += 1;
            continue;
        }
        break;
    }
    if parts.is_empty() {
        let err_tok = sig.get(k).map_or(&tokens[tokens.len() - 1], |&i| &tokens[i]);
        return Err(fail_at_token(err_tok, src));
    }
    if saw_lparen {
        if k >= first || tokens[sig[k]].token != Token::RParen {
            let err_tok = sig.get(k).map_or(&tokens[tokens.len() - 1], |&i| &tokens[i]);
            return Err(fail_at_token(err_tok, src));
        }
        k += 1;
    }
    if k < first && tokens[sig[k]].token == Token::Mul && saw_only {
        return Err(fail_at_token(&tokens[sig[k]], src));
    }
    Ok((if_exists, ObjectName(parts)))
}

/// Entry point called by `parser_ext::alter_table_options`.
pub(crate) fn alter_table_options(tokens: &[TokenWithSpan], src: &SourceMap, foreign: bool) -> Result<ForeignStmt> {
    let eof = tokens.last().ok_or_else(|| PgError::internal("ALTER TABLE without tokens"))?;
    let sig: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
        .map(|(i, _)| i)
        .collect();
    let first = crate::foreign_table::first_alter_action(tokens, &sig);
    let actions = split_actions(tokens, &sig, first, eof, src)?;
    let mut slots: Vec<Option<OptSlot>> = Vec::with_capacity(actions.len());
    let mut non_opt_slices: Vec<&str> = Vec::new();
    for (a, b) in actions {
        let slice = &sig[a..b];
        if let Some(opt) = try_parse_opt_action(tokens, slice, src)? {
            slots.push(Some(opt));
        } else {
            non_opt_slices.push(slice_text(src, &tokens[slice[0]], &tokens[slice[slice.len() - 1]])?);
            slots.push(None);
        }
    }
    if non_opt_slices.is_empty() {
        let (if_exists, table) = parse_header(tokens, &sig, foreign, first, src)?;
        let actions = slots.into_iter().flatten().collect();
        return Ok(ForeignStmt::TableOptions { foreign, if_exists, table, actions });
    }
    let header_start = if foreign { 3 } else { 2 };
    let (Some(&h0), Some(&h1)) = (sig.get(header_start), first.checked_sub(1).and_then(|i| sig.get(i))) else {
        return Err(fail_at_token(eof, src));
    };
    let header_slice = slice_text(src, &tokens[h0], &tokens[h1])?;
    let synth = format!("ALTER TABLE {header_slice} {}", non_opt_slices.join(", "));
    let dialect = PostgreSqlDialect {};
    if let Ok(synth_toks) = Tokenizer::new(&dialect, &synth).tokenize_with_location()
        && crate::parser_extra::alters_table_options(&synth_toks)
    {
        return Err(fail_at_token(eof, src));
    }
    let alter = crate::parser::parse_one(&synth)?;
    let expected_ops = slots.iter().filter(|s| s.is_none()).count();
    let actual_ops = match &alter.parsed {
        Parsed::Ast(ast) => match ast.as_ref() {
            Statement::AlterTable(at) => at.operations.len(),
            _ => return Err(fail_at_token(eof, src)),
        },
        Parsed::Extra(_) => return Err(fail_at_token(eof, src)),
    };
    if actual_ops != expected_ops {
        return Err(PgError::internal("mixed ALTER TABLE action count mismatch"));
    }
    Ok(ForeignStmt::TableMixed { foreign, alter: Box::new(alter), slots })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext_stmt::ExtStmt;
    use crate::extra_stmt::ExtraStatement;

    fn parse_foreign(sql: &str) -> Result<ForeignStmt> {
        let raw = crate::parser::parse_one(sql)?;
        match raw.parsed {
            Parsed::Extra(ExtraStatement::Ext(ExtStmt::Foreign(f))) => Ok(f),
            other => panic!("expected ForeignStmt, got {other:?}"),
        }
    }

    #[test]
    fn pure_options_stays_table_options() {
        let f = parse_foreign("ALTER FOREIGN TABLE ft OPTIONS (SET format 'text'), ALTER COLUMN b OPTIONS (ADD force_not_null 'true')").unwrap();
        match f {
            ForeignStmt::TableOptions { foreign, if_exists, actions, .. } => {
                assert!(foreign);
                assert!(!if_exists);
                assert_eq!(actions.len(), 2);
                assert!(actions[0].0.is_none());
                assert_eq!(actions[1].0.as_ref().unwrap().value, "b");
            }
            other => panic!("expected TableOptions, got {other:?}"),
        }
    }

    #[test]
    fn mixed_preserves_slot_order_and_add_column_options() {
        let sql = "ALTER FOREIGN TABLE IF EXISTS ONLY \"s\".\"ft\" ADD COLUMN b text OPTIONS (force_not_null 'true'), ALTER COLUMN b OPTIONS (SET force_not_null 'false'), OPTIONS (SET format 'text')";
        let f = parse_foreign(sql).unwrap();
        match f {
            ForeignStmt::TableMixed { foreign, alter, slots } => {
                assert!(foreign);
                assert_eq!(slots.len(), 3);
                assert!(slots[0].is_none());
                assert_eq!(slots[1].as_ref().unwrap().0.as_ref().unwrap().value, "b");
                assert!(slots[2].as_ref().unwrap().0.is_none());
                let Parsed::Ast(ast) = alter.parsed else { panic!("expected AST") };
                let Statement::AlterTable(at) = *ast else { panic!("expected AlterTable") };
                assert!(at.if_exists);
                assert!(at.only);
                assert_eq!(at.operations.len(), 1);
            }
            other => panic!("expected TableMixed, got {other:?}"),
        }
        // `*` without ONLY is also valid in PostgreSQL (and incompatible with ONLY).
        assert!(parse_foreign("ALTER FOREIGN TABLE \"s\".\"ft\" * ADD COLUMN b text, OPTIONS (SET format 'text')").is_ok());
        assert!(parse_foreign("ALTER FOREIGN TABLE ONLY \"s\".\"ft\" * ADD COLUMN b text, OPTIONS (SET format 'text')").is_err());
    }

    #[test]
    fn mixed_without_foreign_keyword_and_option_named_set() {
        let sql = "ALTER TABLE ft ALTER COLUMN options OPTIONS (set '1', SET x '2'), ALTER COLUMN a SET DEFAULT 1";
        let f = parse_foreign(sql).unwrap();
        match f {
            ForeignStmt::TableMixed { foreign, slots, .. } => {
                assert!(!foreign);
                assert_eq!(slots.len(), 2);
                let (col, elems) = slots[0].as_ref().unwrap();
                assert_eq!(col.as_ref().unwrap().value, "options");
                assert_eq!(elems[0].action, OptionAction::Add);
                assert_eq!(elems[0].name.value, "set");
                assert_eq!(elems[1].action, OptionAction::Set);
                assert!(slots[1].is_none());
            }
            other => panic!("expected TableMixed, got {other:?}"),
        }
    }

    #[test]
    fn malformed_commas_fail() {
        assert!(parse_foreign("ALTER FOREIGN TABLE ft OPTIONS (SET a '1'),").is_err());
        assert!(parse_foreign("ALTER FOREIGN TABLE ft , OPTIONS (SET a '1')").is_err());
        assert!(parse_foreign("ALTER FOREIGN TABLE ft OPTIONS (SET a '1'), , ADD COLUMN b int").is_err());
    }
}
