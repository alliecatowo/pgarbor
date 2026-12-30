//! Extended statistics and text search statement parsers for [`super`].
use super::super::{is_word, parse_drop_behavior, parse_if_exists, Cx};
use super::common::{alter_act, at_word, definition, if_not_exists};
use crate::ext_stmt::*;
use pgarbor_common::Result;
use sqlparser::tokenizer::Token;

/// `CreateStatsStmt`, `AlterStatsStmt` and the STATISTICS forms of RENAME / OWNER / SET SCHEMA / DROP.
pub(super) fn parse_statistics(cx: &mut Cx<'_>, create: bool, drop: bool) -> Result<ExtStmt> {
    cx.expect_word(if create { "CREATE" } else if drop { "DROP" } else { "ALTER" })?;
    cx.expect_word("STATISTICS")?;
    if drop {
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.object_name())?;
        return Ok(ExtStmt::DropStatistics { names, if_exists, cascade: parse_drop_behavior(cx) });
    }
    if !create {
        let if_exists = parse_if_exists(cx)?;
        let name = cx.object_name()?;
        if at_word(cx, "SET") && !is_word(&cx.p.peek_nth_token(1), "SCHEMA") {
            cx.expect_word("SET")?;
            cx.expect_word("STATISTICS")?;
            let target = if cx.word("DEFAULT") { None } else { Some(cx.signed_int()?) };
            return Ok(ExtStmt::SetStatisticsTarget { name, if_exists, target });
        }
        if if_exists {
            // The grammar has IF EXISTS only for SET STATISTICS.
            cx.expect_word("SET")?;
            return Err(cx.fail_here());
        }
        return Ok(ExtStmt::AlterStatistics { name, action: alter_act(cx, true, true, true)? });
    }
    let if_not_exists = if_not_exists(cx)?;
    let named = if_not_exists || !(at_word(cx, "ON") || cx.peek().token == Token::LParen);
    let name = if named {
        if at_word(cx, "ON") {
            return Err(cx.fail_here());
        }
        Some(cx.object_name()?)
    } else {
        None
    };
    let kinds = if cx.token(&Token::LParen) {
        if cx.peek().token == Token::RParen {
            return Err(cx.fail_here());
        }
        let kinds = cx.comma_list(|c| c.ident())?;
        cx.expect_token(&Token::RParen)?;
        kinds
    } else {
        Vec::new()
    };
    cx.expect_word("ON")?;
    if at_word(cx, "FROM") {
        return Err(cx.fail_here());
    }
    let keys = cx.comma_list(stats_param)?;
    cx.expect_word("FROM")?;
    let from = cx.comma_list(stats_relation)?;
    Ok(ExtStmt::CreateStatistics { if_not_exists, name, kinds, keys, from })
}

/// `stats_param`: `ColId | func_expr_windowless | '(' a_expr ')'`.
fn stats_param(cx: &mut Cx<'_>) -> Result<StatsKeyAst> {
    if cx.token(&Token::LParen) {
        let e = cx.expr()?;
        cx.expect_token(&Token::RParen)?;
        return Ok(StatsKeyAst::Expr(Box::new(e)));
    }
    // A (qualified) name followed by `(` is a function call; `a.b` alone is not in the grammar.
    let mut n = 1;
    while cx.p.peek_nth_token(n).token == Token::Period {
        n += 2;
    }
    if cx.p.peek_nth_token(n).token == Token::LParen {
        let r = cx.p.parse_prefix();
        return Ok(StatsKeyAst::Expr(Box::new(cx.lift(r)?)));
    }
    if n > 1 {
        for _ in 0..n {
            cx.p.next_token();
        }
        return Err(cx.fail_here());
    }
    Ok(StatsKeyAst::Column(cx.ident()?))
}

/// One `table_ref` of CREATE STATISTICS ... FROM. Only `[ONLY] name [*] [[AS] alias]` is a relation.
fn stats_relation(cx: &mut Cx<'_>) -> Result<StatsFromAst> {
    let simple = cx.p.maybe_parse(|p| {
        let only = p.parse_keyword(sqlparser::keywords::Keyword::ONLY);
        let parens = only && p.consume_token(&Token::LParen);
        let name = p.parse_object_name(false)?;
        if parens {
            p.expect_token(&Token::RParen)?;
        }
        // `name *` and `ONLY name` are separate productions: stop at a `*` following ONLY.
        if only && p.peek_token().token == Token::Mul {
            return Ok(None);
        }
        if !only {
            let _ = p.consume_token(&Token::Mul);
        }
        let explicit = p.parse_keyword(sqlparser::keywords::Keyword::AS);
        let alias = if explicit {
            Some(p.parse_identifier()?)
        } else {
            match &p.peek_token().token {
                Token::Word(w) if w.quote_style.is_some() || !JOIN_WORDS.contains(&w.value.to_ascii_uppercase().as_str()) => {
                    Some(p.parse_identifier()?)
                }
                _ => None,
            }
        };
        // Column aliases do not change which relation is named; PG ignores them here.
        if alias.is_some() && p.consume_token(&Token::LParen) {
            p.parse_comma_separated(|p| p.parse_identifier())?;
            p.expect_token(&Token::RParen)?;
        }
        match p.peek_token().token {
            Token::Comma | Token::EOF => Ok(Some((name, alias))),
            _ => p.expected("end of the relation", p.peek_token()),
        }
    });
    match cx.lift(simple)? {
        Some(Some((name, alias))) => return Ok(StatsFromAst::Relation { name, alias }),
        // The parser stands on the offending `*`.
        Some(None) => return Err(cx.fail_here()),
        None => {}
    }
    let r = cx.p.parse_table_and_joins();
    cx.lift(r)?;
    Ok(StatsFromAst::Other)
}

/// Words that continue a `table_ref` instead of naming its alias.
const JOIN_WORDS: &[&str] = &["JOIN", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL", "TABLESAMPLE", "ON", "USING"];

pub(super) fn parse_ts_dictionary(cx: &mut Cx<'_>, create: bool, drop: bool) -> Result<ExtStmt> {
    cx.expect_word(if create { "CREATE" } else if drop { "DROP" } else { "ALTER" })?;
    cx.expect_word("TEXT")?;
    cx.expect_word("SEARCH")?;
    cx.expect_word("DICTIONARY")?;
    if drop {
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.object_name())?;
        return Ok(ExtStmt::DropTsDictionaries { names, if_exists, cascade: parse_drop_behavior(cx) });
    }
    let name = cx.object_name()?;
    if create {
        return Ok(ExtStmt::CreateTsDictionary { name, defs: definition(cx)? });
    }
    if matches!(cx.peek().token, Token::LParen) {
        return Ok(ExtStmt::AlterTsDictionaryOptions { name, defs: definition(cx)? });
    }
    Ok(ExtStmt::AlterTsDictionary { name, action: alter_act(cx, true, true, true)? })
}

pub(super) fn parse_ts_support(cx: &mut Cx<'_>, create: bool, drop: bool) -> Result<ExtStmt> {
    cx.expect_word(if create { "CREATE" } else if drop { "DROP" } else { "ALTER" })?;
    cx.expect_word("TEXT")?;
    cx.expect_word("SEARCH")?;
    let template = !cx.word("PARSER");
    if template {
        cx.expect_word("TEMPLATE")?;
    }
    if drop {
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.object_name())?;
        let cascade = parse_drop_behavior(cx);
        return Ok(ExtStmt::DropTsParsers { template, names, if_exists, cascade });
    }
    let name = cx.object_name()?;
    if create {
        return Ok(ExtStmt::CreateTsSupport { template, name, defs: definition(cx)? });
    }
    Ok(ExtStmt::AlterTsSupport { template, name, action: alter_act(cx, true, false, true)? })
}

pub(super) fn parse_ts_config(cx: &mut Cx<'_>, create: bool, drop: bool) -> Result<ExtStmt> {
    cx.expect_word(if create { "CREATE" } else if drop { "DROP" } else { "ALTER" })?;
    cx.expect_word("TEXT")?;
    cx.expect_word("SEARCH")?;
    cx.expect_word("CONFIGURATION")?;
    if drop {
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.object_name())?;
        return Ok(ExtStmt::DropTsConfig { names, if_exists, cascade: parse_drop_behavior(cx) });
    }
    let name = cx.object_name()?;
    if create {
        return Ok(ExtStmt::CreateTsConfig { name, defs: definition(cx)? });
    }

    let (tokens, action) = if cx.word("DROP") {
        cx.expect_word("MAPPING")?;
        let if_exists = parse_if_exists(cx)?;
        cx.expect_word("FOR")?;
        (cx.comma_list(|c| c.ident())?, TsMappingAst::Drop { if_exists })
    } else if at_word(cx, "ADD") || at_word(cx, "ALTER") {
        let overwrite = cx.word("ALTER");
        if !overwrite {
            cx.expect_word("ADD")?;
        }
        cx.expect_word("MAPPING")?;
        let tokens = if overwrite && at_word(cx, "REPLACE") {
            Vec::new()
        } else {
            cx.expect_word("FOR")?;
            cx.comma_list(|c| c.ident())?
        };
        let action = if overwrite && cx.word("REPLACE") {
            let old = cx.object_name()?;
            cx.expect_word("WITH")?;
            TsMappingAst::Replace { old, new: cx.object_name()? }
        } else {
            cx.expect_word("WITH")?;
            TsMappingAst::Set { overwrite, dictionaries: cx.comma_list(|c| c.object_name())? }
        };
        (tokens, action)
    } else {
        return Ok(ExtStmt::AlterTsConfig { name, action: alter_act(cx, true, true, true)? });
    };
    Ok(ExtStmt::MapTsConfig { name, tokens, action })
}
