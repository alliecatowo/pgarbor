//! Hand parser for the extensibility statements (amendment pgarbor-sql-05), a child module of
//! `parser_extra` so it shares its token cursor `Cx`. Grammar: PostgreSQL 18.6 `gram.y`
//! (`DefineStmt` for OPERATOR / AGGREGATE / COLLATION, `AlterOperatorStmt`, `RemoveOperStmt`,
//! `RemoveAggrStmt`, `CreateOpClassStmt`, `CreateOpFamilyStmt`, `AlterOpFamilyStmt`, `DropOpClassStmt`,
//! `DropOpFamilyStmt`, `CreateCastStmt`, `DropCastStmt`, `CreateConversionStmt`, `AlterCollationStmt`,
//! `CreateExtensionStmt`, `AlterExtensionStmt`, `AlterExtensionContentsStmt`, `RenameStmt`,
//! `AlterObjectSchemaStmt`, `AlterOwnerStmt`, `DropStmt`, `CommentStmt`).
//!
//! Operator names (`all_Op`) are read from the source text of adjacent operator-character tokens,
//! with PostgreSQL's lexer rules: `!=` means `<>`; a multi-character operator that ends in `+` or `-`
//! loses that suffix unless it contains one of `~ ! @ # ^ & | \` ? %`.
use super::{is_word, parse_drop_behavior, parse_if_exists, Cx};
use crate::ext_stmt::*;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::tokenizer::{Token, TokenWithSpan};

#[path = "parser_ext_common.rs"]
mod common;
#[path = "parser_ext_foreign.rs"]
mod foreign;
#[path = "parser_ext_objects.rs"]
mod objects;
#[path = "parser_ext_stats_ts.rs"]
mod stats_ts;

use common::{agg_sig, alter_act, at_word, attribute_action, create_type_body, definition, if_not_exists, oper_name, oper_sig, pos_here, sconst};
pub(super) use foreign::{alters_table_options, create_options, server_clause};
use foreign::{
    col_id, is_import_foreign_schema, parse_alter_event_trigger, parse_alter_publication,
    parse_alter_subscription, parse_create_event_trigger, parse_create_publication,
    parse_create_subscription, parse_foreign_object, parse_import_foreign_schema,
};
use objects::{
    object_ref, parse_alter_extension, parse_alter_opfamily, parse_alter_operator, parse_comment,
    parse_create_access_method, parse_create_aggregate, parse_create_cast, parse_create_extension,
    parse_create_language, parse_create_opclass, parse_create_transform, parse_security_label,
};
use stats_ts::{parse_statistics, parse_ts_config, parse_ts_dictionary, parse_ts_support};


/// Characters of PG's `op_chars`.
const OP_CHARS: &str = "~!@#^&|`?+-*/%<>=";

/// Head words (upper-cased) of the chunk.
fn heads(tokens: &[TokenWithSpan]) -> Vec<String> {
    super::head_words(tokens)
}

/// Does this chunk belong to this parser?
pub(super) fn is_ext_statement(tokens: &[TokenWithSpan]) -> bool {
    let h = heads(tokens);
    let at = |i: usize, w: &str| h.get(i).is_some_and(|x| x == w);
    let verb = at(0, "CREATE") || at(0, "ALTER") || at(0, "DROP");
    if verb && at(1, "TEXT") && at(2, "SEARCH") && (at(3, "CONFIGURATION") || at(3, "DICTIONARY") || at(3, "PARSER") || at(3, "TEMPLATE"))
    {
        return true;
    }
    if verb && (at(1, "OPERATOR") || at(1, "AGGREGATE") || at(1, "COLLATION") || at(1, "CONVERSION") || at(1, "EXTENSION"))
    {
        return true;
    }
    if verb && at(1, "STATISTICS") {
        return true;
    }
    if verb && at(1, "EVENT") && at(2, "TRIGGER") {
        return true;
    }
    if (at(0, "CREATE") || at(0, "ALTER") || at(0, "DROP")) && (at(1, "PUBLICATION") || at(1, "SUBSCRIPTION")) {
        return true;
    }
    if is_foreign_object(&h) || alters_table_options(tokens) || is_import_foreign_schema(&h) {
        return true;
    }
    if is_depends_on_extension(tokens) {
        return true;
    }
    if (at(0, "CREATE") || at(0, "DROP")) && at(1, "ACCESS") && at(2, "METHOD") {
        return true;
    }
    if at(0, "COMMENT") && at(1, "ON") && at(2, "EVENT") {
        return true;
    }
    if at(0, "COMMENT") && at(1, "ON") && (at(2, "PUBLICATION") || at(2, "SUBSCRIPTION")) {
        return true;
    }
    if (at(0, "CREATE") || at(0, "DROP")) && at(1, "TRANSFORM") {
        return true;
    }
    if (at(0, "CREATE") || at(0, "DROP")) && at(1, "CAST") {
        return true;
    }
    // CREATE [OR REPLACE] [TRUSTED] [PROCEDURAL] LANGUAGE; ALTER|DROP [PROCEDURAL] LANGUAGE.
    if at(0, "CREATE") {
        let mut i = 1;
        if at(i, "OR") && at(i + 1, "REPLACE") {
            i += 2;
        }
        if at(i, "TRUSTED") {
            i += 1;
        }
        if at(i, "PROCEDURAL") {
            i += 1;
        }
        if at(i, "LANGUAGE") {
            return true;
        }
    }
    if (at(0, "ALTER") || at(0, "DROP")) && (at(1, "LANGUAGE") || (at(1, "PROCEDURAL") && at(2, "LANGUAGE"))) {
        return true;
    }
    if at(0, "CREATE") && at(1, "DEFAULT") && at(2, "CONVERSION") {
        return true;
    }
    if at(0, "SECURITY") && at(1, "LABEL") {
        return true;
    }
    if at(0, "CREATE") && at(1, "TYPE") {
        return true;
    }
    if at(0, "ALTER") && at(1, "TYPE") {
        return alters_type_definition(tokens);
    }
    if at(0, "COMMENT") && at(1, "ON") {
        return ["OPERATOR", "AGGREGATE", "CAST", "CONVERSION", "COLLATION", "EXTENSION", "STATISTICS", "POLICY", "TEXT", "ACCESS",
            "SERVER", "FOREIGN", "LANGUAGE", "PROCEDURAL", "TABLESPACE", "TRANSFORM"].iter().any(|w| at(2, w));
    }
    false
}

/// CREATE, ALTER or DROP of a FOREIGN DATA WRAPPER, a SERVER or a USER MAPPING. `mapping` is also a role name:
/// only FOR or IF after it makes the statement one on a mapping.
fn is_foreign_object(h: &[String]) -> bool {
    let at = |i: usize, w: &str| h.get(i).is_some_and(|x| x == w);
    (at(0, "CREATE") || at(0, "ALTER") || at(0, "DROP"))
        && (at(1, "SERVER")
            || (at(1, "FOREIGN") && at(2, "DATA") && at(3, "WRAPPER"))
            || (at(1, "USER") && at(2, "MAPPING") && (at(3, "FOR") || at(3, "IF"))))
}

/// `ALTER ... DEPENDS ON EXTENSION`, for every object kind that has it.
fn is_depends_on_extension(tokens: &[TokenWithSpan]) -> bool {
    let words: Vec<&TokenWithSpan> = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let at = |i: usize, w: &str| words.get(i).is_some_and(|t| is_word(t, w));
    let skip_name = |mut i: usize| {
        if !matches!(words.get(i).map(|t| &t.token), Some(Token::Word(_))) {
            return None;
        }
        i += 1;
        while matches!(words.get(i).map(|t| &t.token), Some(Token::Period)) {
            if !matches!(words.get(i + 1).map(|t| &t.token), Some(Token::Word(_))) {
                return None;
            }
            i += 2;
        }
        Some(i)
    };
    if !at(0, "ALTER") {
        return false;
    }
    let routine = at(1, "FUNCTION") || at(1, "PROCEDURE") || at(1, "ROUTINE");
    let trigger = at(1, "TRIGGER");
    let mut name = if at(1, "MATERIALIZED") && at(2, "VIEW") { 3 }
        else if routine || trigger || at(1, "INDEX") { 2 }
        else { return false };
    // Not in this form, but only the word DEPENDS shows that (`depends_after_if_exists`).
    if !routine && !trigger && at(name, "IF") && at(name + 1, "EXISTS") { name += 2; }
    let Some(mut i) = skip_name(name) else { return false };
    if routine && matches!(words.get(i).map(|t| &t.token), Some(Token::LParen)) {
        let mut depth = 1usize;
        i += 1;
        while let Some(t) = words.get(i) {
            i += 1;
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => { depth -= 1; if depth == 0 { break; } }
                _ => {}
            }
        }
        if depth != 0 { return false; }
    }
    if trigger {
        if !at(i, "ON") { return false; }
        let Some(after) = skip_name(i + 1) else { return false };
        i = after;
    }
    if at(i, "NO") { i += 1; }
    at(i, "DEPENDS") && at(i + 1, "ON") && at(i + 2, "EXTENSION")
}

fn parse_depends_on_extension(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    cx.expect_word("ALTER")?;
    let object = if cx.word("TRIGGER") {
        let name = cx.ident()?;
        cx.expect_word("ON")?;
        ObjectRef::Trigger { name, table: cx.object_name()? }
    } else if let Some(misplaced) = depends_after_if_exists(cx)? {
        return Err(misplaced);
    } else {
        object_ref(cx)?
    };
    let no = cx.word("NO");
    cx.expect_word("DEPENDS")?;
    cx.expect_word("ON")?;
    cx.expect_word("EXTENSION")?;
    let extension = cx.ident()?;
    cx.finish()?;
    Ok(ExtStmt::DependsOnExtension { object, no, extension })
}

/// `INDEX` and `MATERIALIZED VIEW` take `IF EXISTS` in their other ALTER forms, so gram.y only fails at
/// the word DEPENDS. `None` (with nothing consumed) for anything else.
fn depends_after_if_exists(cx: &mut Cx<'_>) -> Result<Option<PgError>> {
    let words = if is_word(&cx.peek(), "INDEX") {
        1
    } else if is_word(&cx.peek(), "MATERIALIZED") && is_word(&cx.p.peek_nth_token(1), "VIEW") {
        2
    } else {
        return Ok(None);
    };
    if !is_word(&cx.p.peek_nth_token(words), "IF") || !is_word(&cx.p.peek_nth_token(words + 1), "EXISTS") {
        return Ok(None);
    }
    for _ in 0..words + 2 {
        cx.p.next_token();
    }
    cx.object_name()?;
    // `NO` also starts NO INHERIT, so it is not the word at fault.
    cx.word("NO");
    let at = cx.peek();
    Ok(Some(cx.fail_at(&at)))
}

/// ALTER TYPE forms parsed here: `name SET (`, `name {ADD | DROP | ALTER} ATTRIBUTE`.
fn alters_type_definition(tokens: &[TokenWithSpan]) -> bool {
    alter_type_verb(tokens).is_some_and(|(_, verb, next)| {
        (is_word(verb, "SET") && next.token == Token::LParen)
            || (["ADD", "DROP", "ALTER"].iter().any(|w| is_word(verb, w)) && is_word(next, "ATTRIBUTE"))
            || (is_word(verb, "DROP") && is_word(next, "VALUE"))
    })
}

/// The verb and the word after it in `ALTER TYPE name[.name...] verb next ...`, with the index of the verb among
/// `tokens`. `None` when the statement ends before them.
fn alter_type_verb(tokens: &[TokenWithSpan]) -> Option<(usize, &TokenWithSpan, &TokenWithSpan)> {
    let sig: Vec<usize> = tokens.iter().enumerate().filter(|(_, t)| !matches!(t.token, Token::Whitespace(_))).map(|(i, _)| i).collect();
    let mut k = 3;
    while sig.get(k).is_some_and(|&i| tokens[i].token == Token::Period) {
        k += 2;
    }
    let (&v, &n) = (sig.get(k)?, sig.get(k + 1)?);
    Some((v, &tokens[v], &tokens[n]))
}

/// `ALTER TYPE name DROP VALUE ...` (gram.y rejects it with feature_not_supported at the DROP token); returns the
/// index of that DROP token.
fn drop_enum_value_at(tokens: &[TokenWithSpan]) -> Option<usize> {
    alter_type_verb(tokens).filter(|(_, verb, next)| is_word(verb, "DROP") && is_word(next, "VALUE")).map(|(v, _, _)| v)
}

/// Parse the chunk.
pub(super) fn parse(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let h = heads(&cx.tokens);
    let at = |i: usize, w: &str| h.get(i).is_some_and(|x| x == w);
    if at(0, "COMMENT") {
        return parse_comment(cx);
    }
    if at(1, "STATISTICS") {
        let stmt = parse_statistics(cx, at(0, "CREATE"), at(0, "DROP"))?;
        cx.finish()?;
        return Ok(stmt);
    }
    if is_depends_on_extension(&cx.tokens) {
        return parse_depends_on_extension(cx);
    }
    if at(0, "SECURITY") {
        return parse_security_label(cx);
    }
    if at(1, "TEXT") && at(2, "SEARCH") && at(3, "CONFIGURATION") {
        let stmt = parse_ts_config(cx, at(0, "CREATE"), at(0, "DROP"))?;
        cx.finish()?;
        return Ok(stmt);
    }
    if at(1, "TEXT") && at(2, "SEARCH") && at(3, "DICTIONARY") {
        let stmt = parse_ts_dictionary(cx, at(0, "CREATE"), at(0, "DROP"))?;
        cx.finish()?;
        return Ok(stmt);
    }
    if at(1, "TEXT") && at(2, "SEARCH") && (at(3, "PARSER") || at(3, "TEMPLATE")) {
        let stmt = parse_ts_support(cx, at(0, "CREATE"), at(0, "DROP"))?;
        cx.finish()?;
        return Ok(stmt);
    }
    if at(0, "CREATE") && at(1, "ACCESS") && at(2, "METHOD") {
        let stmt = parse_create_access_method(cx)?;
        cx.finish()?;
        return Ok(stmt);
    }
    if at(0, "DROP") && at(1, "ACCESS") && at(2, "METHOD") {
        cx.expect_word("DROP")?;
        cx.expect_word("ACCESS")?;
        cx.expect_word("METHOD")?;
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|cx| cx.ident())?;
        let cascade = parse_drop_behavior(cx);
        cx.finish()?;
        return Ok(ExtStmt::DropAccessMethod { if_exists, names, cascade });
    }
    if is_import_foreign_schema(&h) {
        let stmt = parse_import_foreign_schema(cx)?;
        cx.finish()?;
        return Ok(ExtStmt::Foreign(stmt));
    }
    if is_foreign_object(&h) || alters_table_options(&cx.tokens) {
        let stmt = parse_foreign_object(cx)?;
        cx.finish()?;
        return Ok(ExtStmt::Foreign(stmt));
    }
    if let Some(v) = drop_enum_value_at(&cx.tokens) {
        cx.expect_word("ALTER")?;
        cx.expect_word("TYPE")?;
        cx.object_name()?;
        cx.expect_word("DROP")?;
        cx.expect_word("VALUE")?;
        if cx.string_const().is_none() {
            return Err(cx.fail_here());
        }
        // PostgreSQL raises 0A000 as soon as the DROP VALUE production reduces, even if another
        // token follows the label. Missing or non-string labels do not reach that production.
        let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "dropping an enum value is not implemented");
        return Err(match cx.src.pos_of_span(cx.tokens[v].span) {
            Some(p) => e.with_position(p),
            None => e,
        });
    }
    let stmt = if at(0, "CREATE") {
        parse_create(cx, &h)?
    } else if at(0, "ALTER") {
        parse_alter(cx)?
    } else {
        parse_drop(cx, &h)?
    };
    cx.finish()?;
    Ok(stmt)
}

fn parse_create(cx: &mut Cx<'_>, h: &[String]) -> Result<ExtStmt> {
    let at = |i: usize, w: &str| h.get(i).is_some_and(|x| x == w);
    let stmt = {
    cx.expect_word("CREATE")?;
    let or_replace = if cx.word("OR") {
        cx.expect_word("REPLACE")?;
        true
    } else {
        false
    };
    if !or_replace && cx.word("EVENT") {
        cx.expect_word("TRIGGER")?;
        parse_create_event_trigger(cx)?
    } else if !or_replace && cx.word("SUBSCRIPTION") {
        parse_create_subscription(cx)?
    } else if !or_replace && cx.word("PUBLICATION") {
        parse_create_publication(cx)?
    } else if cx.word("OPERATOR") {
        if cx.word("FAMILY") {
            let name = cx.object_name()?;
            cx.expect_word("USING")?;
            let method = cx.ident()?;
            ExtStmt::CreateOpFamily { name, method }
        } else if cx.word("CLASS") {
            parse_create_opclass(cx)?
        } else {
            let name = oper_name(cx)?;
            let defs = definition(cx)?;
            ExtStmt::CreateOperator { name, defs }
        }
    } else if at_word(cx, "AGGREGATE") {
        let pos = pos_here(cx);
        cx.expect_word("AGGREGATE")?;
        parse_create_aggregate(cx, or_replace, pos)?
    } else if cx.word("COLLATION") {
        let if_not_exists = if_not_exists(cx)?;
        let name = cx.object_name()?;
        if cx.word("FROM") {
            let from = cx.object_name()?;
            ExtStmt::CreateCollation { if_not_exists, name, from: Some(from), defs: Vec::new() }
        } else {
            let defs = definition(cx)?;
            ExtStmt::CreateCollation { if_not_exists, name, from: None, defs }
        }
    } else if cx.word("CAST") {
        parse_create_cast(cx)?
    } else if at_word(cx, "TRUSTED") || at_word(cx, "PROCEDURAL") || at_word(cx, "LANGUAGE") {
        parse_create_language(cx, or_replace)?
    } else if cx.word("TRANSFORM") {
        parse_create_transform(cx, or_replace)?
    } else if cx.word("DEFAULT") || at_word(cx, "CONVERSION") {
        let is_default = at(1, "DEFAULT");
        cx.expect_word("CONVERSION")?;
        let name = cx.object_name()?;
        cx.expect_word("FOR")?;
        let for_encoding = sconst(cx)?;
        cx.expect_word("TO")?;
        let to_encoding = sconst(cx)?;
        cx.expect_word("FROM")?;
        let func = cx.object_name()?;
        ExtStmt::CreateConversion { is_default, name, for_encoding, to_encoding, func }
    } else if cx.word("EXTENSION") {
        parse_create_extension(cx)?
    } else if cx.word("TYPE") {
        let name = cx.object_name()?;
        ExtStmt::CreateType { name, body: create_type_body(cx)? }
    } else {
        return Err(cx.fail_here());
    }
    };
    Ok(stmt)
}

fn parse_alter(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let stmt = {
    cx.expect_word("ALTER")?;
    if cx.word("OPERATOR") {
        if cx.word("FAMILY") {
            parse_alter_opfamily(cx)?
        } else if cx.word("CLASS") {
            let name = cx.object_name()?;
            cx.expect_word("USING")?;
            let method = cx.ident()?;
            let action = alter_act(cx, true, true, true)?;
            ExtStmt::AlterOpClass { name, method, action }
        } else {
            parse_alter_operator(cx)?
        }
    } else if cx.word("AGGREGATE") {
        let sig = agg_sig(cx)?;
        let action = alter_act(cx, true, true, true)?;
        ExtStmt::AlterAggregate { sig, action }
    } else if cx.word("COLLATION") {
        let name = cx.object_name()?;
        if cx.word("REFRESH") {
            cx.expect_word("VERSION")?;
            ExtStmt::AlterCollation { name, action: None }
        } else {
            let action = alter_act(cx, true, true, true)?;
            ExtStmt::AlterCollation { name, action: Some(action) }
        }
    } else if cx.word("PROCEDURAL") || at_word(cx, "LANGUAGE") {
        cx.expect_word("LANGUAGE")?;
        let name = cx.ident()?;
        let action = alter_act(cx, true, true, false)?;
        ExtStmt::AlterLanguage { name, action }
    } else if cx.word("CONVERSION") {
        let name = cx.object_name()?;
        let action = alter_act(cx, true, true, true)?;
        ExtStmt::AlterConversion { name, action }
    } else if cx.word("SUBSCRIPTION") {
        parse_alter_subscription(cx)?
    } else if cx.word("PUBLICATION") {
        parse_alter_publication(cx)?
    } else if cx.word("EVENT") {
        cx.expect_word("TRIGGER")?;
        parse_alter_event_trigger(cx)?
    } else if cx.word("EXTENSION") {
        parse_alter_extension(cx)?
    } else if cx.word("TYPE") {
        let name = cx.object_name()?;
        if cx.word("SET") {
            ExtStmt::AlterTypeSet { name, defs: definition(cx)? }
        } else {
            ExtStmt::AlterTypeAttributes { name, actions: cx.comma_list(attribute_action)? }
        }
    } else {
        return Err(cx.fail_here());
    }
    };
    Ok(stmt)
}

fn parse_drop(cx: &mut Cx<'_>, h: &[String]) -> Result<ExtStmt> {
    let at = |i: usize, w: &str| h.get(i).is_some_and(|x| x == w);
    let stmt = {
    cx.expect_word("DROP")?;
    if cx.word("SUBSCRIPTION") {
        let if_exists = parse_if_exists(cx)?;
        let name = col_id(cx)?;
        parse_drop_behavior(cx);
        ExtStmt::DropSubscription { name, if_exists }
    } else if cx.word("PUBLICATION") {
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.ident())?;
        let cascade = parse_drop_behavior(cx);
        ExtStmt::DropPublication { if_exists, names, cascade }
    } else if cx.word("EVENT") {
        cx.expect_word("TRIGGER")?;
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.ident())?;
        let cascade = parse_drop_behavior(cx);
        ExtStmt::DropEventTrigger { if_exists, names, cascade }
    } else if at_word(cx, "PROCEDURAL") || at_word(cx, "LANGUAGE") {
        cx.word("PROCEDURAL");
        cx.expect_word("LANGUAGE")?;
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.ident())?;
        let cascade = parse_drop_behavior(cx);
        ExtStmt::DropLanguage { if_exists, names, cascade }
    } else if cx.word("TRANSFORM") {
        let if_exists = parse_if_exists(cx)?;
        cx.expect_word("FOR")?;
        let for_type = cx.data_type()?;
        cx.expect_word("LANGUAGE")?;
        let language = cx.ident()?;
        let cascade = parse_drop_behavior(cx);
        ExtStmt::DropTransform { if_exists, for_type, language, cascade }
    } else if cx.word("OPERATOR") {
        if cx.word("FAMILY") || at(2, "CLASS") {
            let family = !at(2, "CLASS");
            if !family {
                cx.expect_word("CLASS")?;
            }
            let if_exists = parse_if_exists(cx)?;
            let names = cx.comma_list(|c| c.object_name())?;
            cx.expect_word("USING")?;
            let method = cx.ident()?;
            let cascade = parse_drop_behavior(cx);
            if family {
                ExtStmt::DropOpFamily { if_exists, names, method, cascade }
            } else {
                ExtStmt::DropOpClass { if_exists, names, method, cascade }
            }
        } else {
            let if_exists = parse_if_exists(cx)?;
            let sigs = cx.comma_list(oper_sig)?;
            let cascade = parse_drop_behavior(cx);
            ExtStmt::DropOperator { if_exists, sigs, cascade }
        }
    } else if cx.word("AGGREGATE") {
        let if_exists = parse_if_exists(cx)?;
        let sigs = cx.comma_list(agg_sig)?;
        let cascade = parse_drop_behavior(cx);
        ExtStmt::DropAggregate { if_exists, sigs, cascade }
    } else if cx.word("CAST") {
        let if_exists = parse_if_exists(cx)?;
        cx.expect_token(&Token::LParen)?;
        let source = cx.data_type()?;
        cx.expect_word("AS")?;
        let target = cx.data_type()?;
        cx.expect_token(&Token::RParen)?;
        let cascade = parse_drop_behavior(cx);
        ExtStmt::DropCast { if_exists, source, target, cascade }
    } else if cx.word("CONVERSION") {
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.object_name())?;
        let cascade = parse_drop_behavior(cx);
        ExtStmt::DropConversion { if_exists, names, cascade }
    } else if cx.word("COLLATION") {
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.object_name())?;
        let cascade = parse_drop_behavior(cx);
        ExtStmt::DropCollation { if_exists, names, cascade }
    } else if cx.word("EXTENSION") {
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.ident())?;
        let cascade = parse_drop_behavior(cx);
        ExtStmt::DropExtension { if_exists, names, cascade }
    } else {
        return Err(cx.fail_here());
    }
    };
    Ok(stmt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser_extra::ExtraStatement;

    fn seclabel_object(sql: &str) -> ObjectRef {
        match crate::parse_one(sql).expect("parses").parsed {
            crate::Parsed::Extra(ExtraStatement::Ext(ExtStmt::SecurityLabel { object, .. })) => object,
            other => panic!("unexpected statement for {sql}: {other:?}"),
        }
    }

    #[test]
    fn security_label_preserves_typed_object_refs() {
        assert!(matches!(
            seclabel_object("SECURITY LABEL FOR p ON LANGUAGE plpgsql IS 'x'"),
            ObjectRef::Named { keyword, name } if keyword == "LANGUAGE" && name.to_string() == "plpgsql"
        ));
        assert!(matches!(
            seclabel_object("SECURITY LABEL FOR p ON PROCEDURAL LANGUAGE plpgsql IS 'x'"),
            ObjectRef::Named { keyword, name } if keyword == "LANGUAGE" && name.to_string() == "plpgsql"
        ));
        assert!(matches!(
            seclabel_object("SECURITY LABEL FOR p ON PUBLICATION pub1 IS 'x'"),
            ObjectRef::Publication(id) if id.value == "pub1"
        ));
        assert!(matches!(
            seclabel_object("SECURITY LABEL FOR p ON SUBSCRIPTION sub1 IS 'x'"),
            ObjectRef::Subscription(id) if id.value == "sub1"
        ));
        assert!(matches!(
            seclabel_object("SECURITY LABEL FOR p ON EVENT TRIGGER et1 IS 'x'"),
            ObjectRef::EventTrigger(id) if id.value == "et1"
        ));
    }
}
