//! Temporal keys: `PRIMARY KEY (id, valid WITHOUT OVERLAPS)`, `UNIQUE (...)` alike, and the `PERIOD`
//! columns of a foreign key. sqlparser 0.63 has neither, so the clause is recorded in
//! `TableLayout::syntax_markers` keyed by the exact source `Span` of its token; `binder::ddl_constraint`
//! reads it back.
use pgarbor_common::Result;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::parser::{bare_word, unexpected_token};
use crate::source::SourceMap;
use crate::table_layout::{SyntaxMarker, SyntaxMarkerEntry, WITHOUT_OVERLAPS_PLACEHOLDER};

pub(crate) fn mark(
    mut toks: Vec<TokenWithSpan>,
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let words: Vec<String> = sig.iter().map(|&i| bare_word(&toks[i].token).unwrap_or_default()).collect();
    if !matches!(words.first().map(String::as_str), Some("CREATE" | "ALTER"))
        || !words.iter().any(|w| w == "OVERLAPS" || w == "PERIOD")
    {
        return Ok(toks);
    }
    let is = |k: usize, word: &str| words.get(k).is_some_and(|w| w == word);
    let mut remove = vec![false; toks.len()];
    let mut k = 0;
    while k < sig.len() {
        let key = (is(k, "PRIMARY") && is(k + 1, "KEY")).then_some(k + 2).or_else(|| {
            let nulls = if is(k + 1, "NULLS") { 2 + usize::from(is(k + 2, "NOT")) } else { 0 };
            is(k, "UNIQUE").then_some(k + 1 + nulls)
        });
        let reference = (is(k, "FOREIGN") && is(k + 1, "KEY")).then_some(k + 2).or_else(|| {
            let mut name = k + 1;
            while is(k, "REFERENCES") && sig.get(name + 1).is_some_and(|&i| toks[i].token == Token::Period) {
                name += 2;
            }
            is(k, "REFERENCES").then_some(name + 1)
        });
        let Some(open) = key.or(reference).filter(|open| sig.get(*open).is_some_and(|&i| toks[i].token == Token::LParen))
        else {
            k += 1;
            continue;
        };
        let Some(close) = (open..sig.len()).find(|&at| toks[sig[at]].token == Token::RParen) else { return Ok(toks) };
        k = open + 1;
        if key.is_some() {
            // `ColId WITHOUT OVERLAPS`, last in the list.
            let after_name = |at: &usize| *at > open + 1 && !matches!(toks[sig[at - 1]].token, Token::Comma);
            let Some(at) = (open + 1..close).find(|at| is(*at, "WITHOUT") && is(at + 1, "OVERLAPS") && after_name(at)) else {
                continue;
            };
            if at + 2 != close {
                return Err(unexpected_token(&toks, sig[at + 2], src));
            }
            toks[sig[at]].token = Token::Word(Word {
                value: WITHOUT_OVERLAPS_PLACEHOLDER.to_string(),
                quote_style: Some('"'),
                keyword: sqlparser::keywords::Keyword::NoKeyword,
            });
            syntax_markers.push(SyntaxMarkerEntry {
                span: toks[sig[at]].span,
                marker: SyntaxMarker::WithoutOverlaps,
            });
            remove[sig[at + 1]] = true;
        } else if close >= open + 5 && is(close - 2, "PERIOD") && toks[sig[close - 3]].token == Token::Comma {
            // `ColId, ..., PERIOD ColId`.
            if matches!(toks[sig[close - 1]].token, Token::Word(_)) {
                syntax_markers.push(SyntaxMarkerEntry {
                    span: toks[sig[close - 1]].span,
                    marker: SyntaxMarker::PeriodColumn,
                });
                remove[sig[close - 2]] = true;
            }
        }
    }
    let mut at = 0;
    toks.retain(|_| {
        at += 1;
        !remove[at - 1]
    });
    Ok(toks)
}

#[cfg(test)]
mod tests {
    use crate::parser::parse;

    #[test]
    fn the_clauses_stand_only_where_the_grammar_has_them() {
        for sql in [
            "CREATE TABLE t (a int4range, v daterange, PRIMARY KEY (a, v WITHOUT OVERLAPS))",
            "ALTER TABLE t ADD CONSTRAINT k UNIQUE NULLS NOT DISTINCT (a, v WITHOUT OVERLAPS) INCLUDE (b)",
            "ALTER TABLE t ADD FOREIGN KEY (a, PERIOD v) REFERENCES s.p (a, PERIOD \"V\")",
            "CREATE TABLE t (without int, period int, UNIQUE (without), PRIMARY KEY (period, without))",
        ] {
            parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        for (sql, near) in [
            ("CREATE TABLE t (a int4range, v daterange, PRIMARY KEY (a WITHOUT OVERLAPS, v))", ","),
            ("ALTER TABLE t ADD UNIQUE (a, v WITHOUT OVERLAPS x)", "x"),
        ] {
            let error = parse(sql).err().unwrap_or_else(|| panic!("{sql} parsed"));
            assert_eq!(error.message, format!("syntax error at or near \"{near}\""), "{sql}");
        }
    }
}
