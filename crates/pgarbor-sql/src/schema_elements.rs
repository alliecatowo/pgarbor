//! `CREATE SCHEMA name schema_element [...]` (PG gram.y `OptSchemaEltList`, `parse_utilcmd.c`
//! `transformCreateSchemaStmtElements`).
//!
//! sqlparser reads only the `CREATE SCHEMA` header, so the parser cuts the token stream at the first
//! element and parses every element as a statement of its own ([`split`], [`check_element`]). The
//! executor creates the schema, then asks [`arrange`] for the elements in PostgreSQL's execution
//! order (sequences, tables, views, indexes, triggers, grants), each one checked and qualified for
//! the new schema.
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{Ident, ObjectName, ObjectNamePart, Spanned, Statement};
use sqlparser::tokenizer::{Token, TokenWithSpan};

use crate::diag;
use crate::extra_stmt::ExtraStatement;
use crate::names::fold_ident;
use crate::parser::{Parsed, RawStatement};
use crate::source::SourceMap;
use crate::trigger_stmt::TriggerStmt;

fn significant(toks: &[TokenWithSpan]) -> Vec<usize> {
    (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect()
}

/// The unquoted word at `toks[i]`, upper-cased.
fn word(toks: &[TokenWithSpan], i: usize) -> Option<String> {
    match &toks.get(i)?.token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
        _ => None,
    }
}

/// Token ranges `[start, end)` of the schema elements of a `CREATE SCHEMA` statement; empty when
/// `toks` is another statement or has no elements. `CREATE` and `GRANT` are reserved words, so
/// outside parentheses they start an element unless they follow `.` or `AS` (a name there) or
/// belong to `WITH GRANT OPTION`.
pub(crate) fn split(toks: &[TokenWithSpan]) -> Vec<(usize, usize)> {
    let sig = significant(toks);
    let at = |k: usize| sig.get(k).and_then(|&i| word(toks, i));
    if at(0).as_deref() != Some("CREATE") || at(1).as_deref() != Some("SCHEMA") {
        return Vec::new();
    }
    let mut starts: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    let mut grant_privileges = false;
    for k in 2..sig.len() {
        match toks[sig[k]].token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && matches!(at(k).as_deref(), Some("ON" | "TO")) {
            grant_privileges = false;
        }
        let starts_element = match at(k).as_deref() {
            Some("CREATE") => !grant_privileges,
            Some("GRANT") => at(k - 1).as_deref() != Some("WITH"),
            _ => false,
        };
        let is_name = matches!(toks[sig[k - 1]].token, Token::Period) || at(k - 1).as_deref() == Some("AS");
        if depth == 0 && starts_element && !is_name {
            starts.push(k);
            grant_privileges = at(k).as_deref() == Some("GRANT");
        }
    }
    let ends = starts.iter().skip(1).copied().chain(std::iter::once(sig.len()));
    starts.iter().zip(ends).map(|(&s, e)| (sig[s], sig[e - 1] + 1)).collect()
}

/// gram.y `schema_stmt` is CREATE TABLE, INDEX, SEQUENCE, TRIGGER, VIEW and GRANT; any other
/// `CREATE` is a syntax error at the word that names the object.
pub(crate) fn check_element(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig = significant(toks);
    let at = |k: usize| sig.get(k).and_then(|&i| word(toks, i));
    if at(0).as_deref() == Some("GRANT") {
        return Ok(());
    }
    let mut k = 1;
    if at(k).as_deref() == Some("OR") && at(k + 1).as_deref() == Some("REPLACE") {
        k += 2;
    }
    let element = matches!(
        at(k).as_deref(),
        Some(
            "TABLE" | "TEMP" | "TEMPORARY" | "LOCAL" | "GLOBAL" | "UNLOGGED" | "UNIQUE" | "INDEX" | "SEQUENCE"
                | "TRIGGER" | "CONSTRAINT" | "VIEW" | "RECURSIVE"
        )
    );
    if element {
        return Ok(());
    }
    Err(match sig.get(k) {
        Some(&i) => {
            let start = src.byte_offset(toks[i].span.start).unwrap_or(0);
            let end = src.byte_offset(toks[i].span.end).unwrap_or(start);
            diag::syntax_error_near(src.slice(start, end), src.char_pos(toks[i].span.start))
        }
        None => diag::syntax_error_eof(src.end_pos()),
    })
}

/// The parsed element must be one of the forms allowed by `schema_stmt`. `CREATE TABLE ... AS`
/// and role-membership grants are separate grammar productions outside this list.
pub(crate) fn check_parsed_element(parsed: &Parsed, toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let invalid_keyword = match parsed {
        Parsed::Ast(stmt) if matches!(&**stmt, Statement::CreateTable(ct) if ct.query.is_some()) => "AS",
        Parsed::Extra(ExtraStatement::GrantRole { .. }) => "TO",
        _ => return Ok(()),
    };
    let pos = significant(toks).into_iter().find(|&i| word(toks, i).as_deref() == Some(invalid_keyword));
    Err(match pos {
        Some(i) => crate::syntax_error::token_problem(&toks[i], src),
        None => diag::syntax_error_eof(src.end_pos()),
    })
}

/// The name an element is created under (its table's name for indexes and triggers).
fn target_name(stmt: &mut RawStatement) -> Option<&mut ObjectName> {
    match &mut stmt.parsed {
        Parsed::Ast(ast) => match &mut **ast {
            Statement::CreateTable(ct) => Some(&mut ct.name),
            Statement::CreateView(v) => Some(&mut v.name),
            Statement::CreateIndex(ix) => Some(&mut ix.table_name),
            Statement::CreateTrigger(t) => Some(&mut t.table_name),
            _ => None,
        },
        Parsed::Extra(ExtraStatement::CreateSequence { name, .. }) => Some(name),
        Parsed::Extra(ExtraStatement::Trigger(TriggerStmt::Create(t))) => Some(&mut t.table),
        Parsed::Extra(_) => None,
    }
}

/// Execution order of an element.
fn rank(stmt: &RawStatement) -> u8 {
    match &stmt.parsed {
        Parsed::Extra(ExtraStatement::CreateSequence { .. }) => 0,
        Parsed::Extra(ExtraStatement::Trigger(_)) => 4,
        Parsed::Extra(_) => 5,
        Parsed::Ast(ast) => match &**ast {
            Statement::CreateSequence { .. } => 0,
            Statement::CreateTable(_) => 1,
            Statement::CreateView(_) => 2,
            Statement::CreateIndex(_) => 3,
            Statement::CreateTrigger(_) => 4,
            _ => 5,
        },
    }
}

/// The elements of `CREATE SCHEMA schema` in execution order. An element that names another schema is
/// 42P15; one that names none is qualified with the new schema (PG `setSchemaName`).
pub fn arrange(elements: &[RawStatement], schema: &str) -> Result<Vec<RawStatement>> {
    let mut out = elements.to_vec();
    for stmt in &mut out {
        let markers = stmt.table_layout.as_ref().map(|l| l.syntax_markers.clone()).unwrap_or_default();
        let Some(name) = target_name(stmt) else { continue };
        // The parser puts clauses that the AST lacks in front of the name, as placeholder parts
        // backed by typed syntax markers (or legacy NUL-prefixed parts).
        let is_marker = |i: &Ident| {
            i.value.starts_with('\0')
                || markers.iter().any(|e| {
                    e.span == i.span
                        && matches!(
                            e.marker,
                            crate::table_layout::SyntaxMarker::Tablespace(_)
                                | crate::table_layout::SyntaxMarker::TableAm(_)
                                | crate::table_layout::SyntaxMarker::Only
                        )
                })
        };
        let own = name.0.len().saturating_sub(1);
        let mut written = name.0.iter().take(own).filter_map(|p| p.as_ident()).filter(|i| !is_marker(i));
        let written = written.next_back().map(fold_ident);
        match written {
            Some(s) if s != schema => {
                return Err(PgError::new(
                    SqlState::INVALID_SCHEMA_DEFINITION,
                    format!("CREATE specifies a schema ({s}) different from the one being created ({schema})"),
                ))
            }
            Some(_) => {}
            None => {
                let span = name.span();
                let qualifier = Ident { value: schema.to_string(), quote_style: Some('"'), span };
                name.0.insert(own, ObjectNamePart::Identifier(qualifier));
            }
        }
    }
    out.sort_by_key(rank);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    fn elements(sql: &str) -> Vec<RawStatement> {
        parse(sql).expect("parses").remove(0).schema_elements
    }

    #[test]
    fn elements_split_at_reserved_words_only() {
        let e = elements(
            "CREATE SCHEMA s CREATE TABLE t (a int) CREATE VIEW v AS SELECT a AS create, 1 AS grant FROM t \
             GRANT SELECT ON t TO PUBLIC WITH GRANT OPTION CREATE INDEX i ON t (a)",
        );
        let texts: Vec<&str> = e.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts.len(), 4);
        assert_eq!(texts[0], "CREATE TABLE t (a int)");
        assert_eq!(texts[2], "GRANT SELECT ON t TO PUBLIC WITH GRANT OPTION");
        assert_eq!(e[3].pos, 141);
        assert!(elements("CREATE SCHEMA s").is_empty());
    }

    #[test]
    fn only_schema_statements_are_elements() {
        for (sql, near, pos) in [
            ("CREATE SCHEMA s CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'select 1'", "FUNCTION", 24),
            ("CREATE SCHEMA s CREATE MATERIALIZED VIEW m AS SELECT 1", "MATERIALIZED", 24),
            ("CREATE SCHEMA s CREATE TABLE t AS SELECT 1", "AS", 32),
            ("CREATE SCHEMA s GRANT existing_role TO existing_member", "TO", 37),
            ("create schema s grant existing_role to existing_member", "to", 37),
        ] {
            let e = parse(sql).expect_err("not a schema element");
            assert_eq!(e.message, format!("syntax error at or near \"{near}\""));
            assert_eq!(e.position, Some(pos), "{sql}");
        }
    }

    #[test]
    fn arrange_orders_and_qualifies() {
        let e = elements("CREATE SCHEMA s CREATE VIEW v AS SELECT 1 CREATE INDEX i ON t (a) CREATE TABLE s.t (a int) CREATE SEQUENCE q");
        let order: Vec<u8> = arrange(&e, "s").expect("arranged").iter().map(rank).collect();
        assert_eq!(order, [0, 1, 2, 3]);
        let err = arrange(&e, "other").expect_err("wrong schema");
        assert_eq!(err.sqlstate.code(), "42P15");
        assert_eq!(err.message, "CREATE specifies a schema (s) different from the one being created (other)");
    }
}
