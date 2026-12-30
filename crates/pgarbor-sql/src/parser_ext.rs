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
use super::{is_eof, is_word, parse_drop_behavior, parse_if_exists, role_spec, Cx};
use crate::diag;
use crate::strict_check::NON_COLID_KEYWORDS;
use crate::ext_stmt::*;
use pgarbor_catalog::ddl::foreign::OptionAction;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{
    ArgMode, DataType, Expr, Ident, ObjectName, ObjectNamePart, OperateFunctionArg, UserDefinedTypeCompositeAttributeDef,
    UserDefinedTypeRepresentation,
};
use sqlparser::tokenizer::{Token, TokenWithSpan};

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
    } else if at(0, "ALTER") {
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
    } else {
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
    cx.finish()?;
    Ok(stmt)
}

/// `CREATE TYPE name` ... (gram.y `DefineStmt`).
fn create_type_body(cx: &mut Cx<'_>) -> Result<CreateTypeBody> {
    if is_eof(&cx.peek()) {
        return Ok(CreateTypeBody::Shell);
    }
    if !cx.word("AS") {
        return Ok(CreateTypeBody::Base(definition(cx)?));
    }
    if cx.word("RANGE") {
        return Ok(CreateTypeBody::Range(definition(cx)?));
    }
    let is_enum = cx.word("ENUM");
    cx.expect_token(&Token::LParen)?;
    let empty = cx.peek().token == Token::RParen;
    let listed = if is_enum {
        let labels = if empty { Vec::new() } else { cx.comma_list(enum_label)? };
        UserDefinedTypeRepresentation::Enum { labels }
    } else {
        let attributes = if empty { Vec::new() } else { cx.comma_list(composite_attribute)? };
        UserDefinedTypeRepresentation::Composite { attributes }
    };
    cx.expect_token(&Token::RParen)?;
    Ok(CreateTypeBody::Listed(listed))
}

fn enum_label(cx: &mut Cx<'_>) -> Result<Ident> {
    Ok(Ident::with_quote('\'', sconst(cx)?))
}

/// `TableFuncElement`: `ColId Typename [COLLATE any_name]`.
fn composite_attribute(cx: &mut Cx<'_>) -> Result<UserDefinedTypeCompositeAttributeDef> {
    let name = attribute_name(cx)?;
    let (data_type, collation) = attribute_type(cx)?;
    Ok(UserDefinedTypeCompositeAttributeDef { name, data_type, collation })
}

/// `ColId`: a reserved word is a syntax error.
fn attribute_name(cx: &mut Cx<'_>) -> Result<Ident> {
    let t = cx.peek();
    match &t.token {
        Token::Word(w)
            if w.quote_style.is_none() && RESERVED_DEF_WORDS.contains(&w.value.to_ascii_lowercase().as_str()) =>
        {
            Err(cx.fail_at(&t))
        }
        _ => cx.ident(),
    }
}

/// `Typename [COLLATE any_name]`.
fn attribute_type(cx: &mut Cx<'_>) -> Result<(DataType, Option<ObjectName>)> {
    let t = cx.peek();
    if !matches!(t.token, Token::Word(_)) {
        return Err(cx.fail_at(&t));
    }
    let data_type = cx.data_type()?;
    let collation = if cx.word("COLLATE") { Some(cx.object_name()?) } else { None };
    Ok((data_type, collation))
}

/// gram.y `alter_type_cmd`.
fn attribute_action(cx: &mut Cx<'_>) -> Result<AttributeAction> {
    let kind = if cx.word("ADD") {
        cx.expect_word("ATTRIBUTE")?;
        let name = attribute_name(cx)?;
        let (data_type, collation) = attribute_type(cx)?;
        AttributeChange::Add { name, data_type, collation }
    } else if cx.word("DROP") {
        cx.expect_word("ATTRIBUTE")?;
        AttributeChange::Drop { if_exists: parse_if_exists(cx)?, name: attribute_name(cx)? }
    } else {
        cx.expect_word("ALTER")?;
        cx.expect_word("ATTRIBUTE")?;
        let name = attribute_name(cx)?;
        if cx.word("SET") {
            cx.expect_word("DATA")?;
        }
        cx.expect_word("TYPE")?;
        let (data_type, collation) = attribute_type(cx)?;
        AttributeChange::AlterType { name, data_type, collation }
    };
    Ok(AttributeAction { kind, cascade: parse_drop_behavior(cx) })
}

// ------------------------------------------------------------------------------------------------
// small helpers

fn at_word(cx: &Cx<'_>, kw: &str) -> bool {
    is_word(&cx.peek(), kw)
}

fn pos_here(cx: &Cx<'_>) -> Option<u32> {
    let t = cx.peek();
    cx.src.pos_of_span(t.span)
}

fn if_not_exists(cx: &mut Cx<'_>) -> Result<bool> {
    if at_word(cx, "IF") {
        cx.expect_word("IF")?;
        cx.expect_word("NOT")?;
        cx.expect_word("EXISTS")?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn sconst(cx: &mut Cx<'_>) -> Result<String> {
    match cx.string_const() {
        Some(s) => Ok(s),
        None => Err(cx.fail_here()),
    }
}

/// `Iconst`.
fn iconst(cx: &mut Cx<'_>) -> Result<i32> {
    let t = cx.peek();
    match &t.token {
        Token::Number(n, _) if n.bytes().all(|b| b.is_ascii_digit()) => {
            let v = n.parse::<i32>().map_err(|_| cx.fail_at(&t))?;
            cx.p.next_token();
            Ok(v)
        }
        _ => Err(cx.fail_at(&t)),
    }
}

/// Source text of a token.
fn token_text(cx: &Cx<'_>, t: &TokenWithSpan) -> Option<String> {
    let s = cx.src.byte_offset(t.span.start)?;
    let e = cx.src.byte_offset(t.span.end)?;
    Some(cx.src.slice(s, e).to_string())
}

/// Is the token made only of operator characters (by its source text)?
fn op_token_text(cx: &Cx<'_>, t: &TokenWithSpan) -> Option<String> {
    if matches!(t.token, Token::EOF | Token::Whitespace(_) | Token::LParen | Token::RParen | Token::Comma) {
        return None;
    }
    match &t.token {
        Token::Word(w) if w.quote_style.is_some() => return None,
        Token::Word(w) if !w.value.chars().all(|c| OP_CHARS.contains(c)) => return None,
        _ => {}
    }
    let text = token_text(cx, t)?;
    if !text.is_empty() && text.chars().all(|c| OP_CHARS.contains(c)) {
        Some(text)
    } else {
        None
    }
}

/// `all_Op`: read one operator (adjacent operator-character tokens), applying the lexer rules.
fn all_op(cx: &mut Cx<'_>) -> Result<(String, Option<u32>)> {
    let first = cx.peek();
    let pos = cx.src.pos_of_span(first.span);
    let mut toks: Vec<(String, TokenWithSpan)> = Vec::new();
    // Collect adjacent operator tokens without consuming.
    let mut idx = 0usize;
    loop {
        let t = cx.p.peek_nth_token(idx);
        let Some(text) = op_token_text(cx, &t) else { break };
        if let Some((_, prev)) = toks.last()
            && prev.span.end != t.span.start {
                break;
            }
        // A comment start ends the operator (`--`, `/*`): the tokenizer already split them out.
        toks.push((text, t));
        idx += 1;
    }
    if toks.is_empty() {
        return Err(cx.fail_at(&first));
    }
    let full: String = toks.iter().map(|(s, _)| s.as_str()).collect();
    // PG scan.l: trim trailing '+'/'-' of a multi-char operator without special characters.
    let mut keep = full.len();
    if full.len() > 1 && !full.chars().any(|c| "~!@#^&|`?%".contains(c)) {
        let b = full.as_bytes();
        while keep > 1 && (b[keep - 1] == b'+' || b[keep - 1] == b'-') {
            keep -= 1;
        }
    }
    let mut consumed = 0usize;
    let mut n = 0usize;
    for (s, _) in &toks {
        if consumed + s.len() > keep {
            break;
        }
        consumed += s.len();
        n += 1;
    }
    if consumed != keep || n == 0 {
        return Err(cx.fail_at(&toks[n.min(toks.len() - 1)].1));
    }
    for _ in 0..n {
        cx.p.next_token();
    }
    let mut name = full[..keep].to_string();
    if name == "!=" {
        name = "<>".to_string();
    }
    Ok((name, pos))
}

/// `any_operator`: `[ColId .]* all_Op`.
fn oper_name(cx: &mut Cx<'_>) -> Result<OperName> {
    let pos = pos_here(cx);
    let mut schema: Option<Ident> = None;
    loop {
        let t = cx.peek();
        match &t.token {
            Token::Word(w) if op_token_text(cx, &t).is_none() => {
                let next = cx.p.peek_nth_token(1);
                if !matches!(next.token, Token::Period) {
                    // PG reads a name as ColId and then needs `.`: a non-keyword name is accepted
                    // and the error lands on the token after it (`IF EXISTS` in a list is `IF` then
                    // `EXISTS`); a reserved or type_func_name keyword fails on itself.
                    if w.quote_style.is_some() || !NON_COLID_KEYWORDS.contains(&w.value.to_ascii_lowercase().as_str()) {
                        return Err(cx.fail_at(&next));
                    }
                    return Err(cx.fail_at(&t));
                }
                if schema.is_some() {
                    // catalog.schema.op: PG accepts it grammatically; keep the last two parts.
                }
                schema = Some(Ident { value: w.value.clone(), quote_style: w.quote_style, span: t.span });
                cx.p.next_token();
                cx.p.next_token();
            }
            _ => break,
        }
    }
    let first = cx.peek();
    let (name, _) = all_op(cx)?;
    // `=>` is its own token in PG's grammar and `/*` always opens a comment: neither is an operator name.
    if name == "=>" || name.contains("/*") || name.contains("--") {
        return Err(cx.fail_at(&first));
    }
    Ok(OperName { schema, name, pos })
}

/// `qual_all_Op`: `all_Op | OPERATOR ( any_operator )`.
fn qual_all_op(cx: &mut Cx<'_>) -> Result<OperName> {
    if at_word(cx, "OPERATOR") && matches!(cx.p.peek_nth_token(1).token, Token::LParen) {
        cx.p.next_token();
        cx.p.next_token();
        let n = oper_name(cx)?;
        cx.expect_token(&Token::RParen)?;
        Ok(n)
    } else {
        let pos = pos_here(cx);
        let (name, _) = all_op(cx)?;
        Ok(OperName { schema: None, name, pos })
    }
}

/// `oper_argtypes`.
fn oper_argtypes(cx: &mut Cx<'_>) -> Result<(OperArg, OperArg)> {
    cx.expect_token(&Token::LParen)?;
    let left = oper_arg(cx)?;
    if !cx.token(&Token::Comma) {
        let t = cx.peek();
        // A lone `(NONE)` is read as the start of `NONE, type`, so it fails at the `)`.
        if matches!(t.token, Token::RParen) && left.is_some() {
            return Err(diag::syntax("missing argument", cx.src.pos_of_span(t.span))
                .with_hint("Use NONE to denote the missing argument of a unary operator."));
        }
        return Err(cx.fail_at(&t));
    }
    let right = oper_arg(cx)?;
    if left.is_none() && right.is_none() {
        // `(NONE, NONE)` is not in the grammar.
        return Err(cx.fail_here());
    }
    cx.expect_token(&Token::RParen)?;
    Ok((left, right))
}

fn oper_arg(cx: &mut Cx<'_>) -> Result<OperArg> {
    if at_word(cx, "NONE") {
        cx.p.next_token();
        Ok(None)
    } else {
        Ok(Some(cx.data_type()?))
    }
}

/// `operator_with_argtypes`.
fn oper_sig(cx: &mut Cx<'_>) -> Result<OperSig> {
    let name = oper_name(cx)?;
    let (left, right) = oper_argtypes(cx)?;
    Ok(OperSig { name, left, right })
}

/// `definition`: `( def_elem [, ...] )`.
fn definition(cx: &mut Cx<'_>) -> Result<Vec<DefElem>> {
    cx.expect_token(&Token::LParen)?;
    let list = cx.comma_list(def_elem)?;
    cx.expect_token(&Token::RParen)?;
    Ok(list)
}

/// `def_elem`: `ColLabel [= def_arg]`.
fn def_elem(cx: &mut Cx<'_>) -> Result<DefElem> {
    let t = cx.peek();
    let pos = cx.src.pos_of_span(t.span);
    let name = match &t.token {
        Token::Word(w) if op_token_text(cx, &t).is_none() => {
            if w.quote_style.is_some() {
                w.value.clone()
            } else {
                w.value.to_ascii_lowercase()
            }
        }
        _ => return Err(cx.fail_at(&t)),
    };
    cx.p.next_token();
    let (arg, arg_pos) = if cx.token(&Token::Eq) {
        let arg_pos = cx.src.pos_of_span(cx.peek().span);
        (Some(def_arg(cx)?), arg_pos)
    } else {
        (None, None)
    };
    Ok(DefElem { name, arg, pos, arg_pos })
}

/// Reserved keywords that `def_arg` accepts as plain strings (a subset: the ones that can appear).
const RESERVED_DEF_WORDS: &[&str] = &[
    "all", "analyse", "analyze", "and", "any", "array", "as", "asc", "asymmetric", "both", "case", "cast", "check",
    "collate", "column", "constraint", "create", "current_catalog", "current_date", "current_role", "current_time",
    "current_timestamp", "current_user", "default", "deferrable", "desc", "distinct", "do", "else", "end", "except",
    "false", "fetch", "for", "foreign", "from", "grant", "group", "having", "in", "initially", "intersect", "into",
    "lateral", "leading", "limit", "localtime", "localtimestamp", "not", "null", "offset", "on", "only", "or",
    "order", "placing", "primary", "references", "returning", "select", "session_user", "some", "symmetric",
    "system_user", "table", "then", "to", "trailing", "true", "union", "unique", "user", "using", "variadic", "when",
    "where", "window", "with",
];

/// `def_arg`.
fn def_arg(cx: &mut Cx<'_>) -> Result<DefArg> {
    let t = cx.peek();
    if let Some(s) = cx.string_const() {
        return Ok(DefArg::String(s));
    }
    match &t.token {
        Token::Number(..) => return Ok(DefArg::Number(cx.numeric()?)),
        Token::Plus | Token::Minus if matches!(cx.p.peek_nth_token(1).token, Token::Number(..)) => {
            return Ok(DefArg::Number(cx.numeric()?));
        }
        _ => {}
    }
    if op_token_text(cx, &t).is_some() {
        return Ok(DefArg::Operator(qual_all_op(cx)?));
    }
    if let Token::Word(w) = &t.token
        && w.quote_style.is_none() {
            let lower = w.value.to_ascii_lowercase();
            if lower == "operator" && matches!(cx.p.peek_nth_token(1).token, Token::LParen) {
                return Ok(DefArg::Operator(qual_all_op(cx)?));
            }
            if lower == "none" {
                cx.p.next_token();
                return Ok(DefArg::Keyword(lower));
            }
            if lower == "setof" && matches!(cx.p.peek_nth_token(1).token, Token::Word(_)) {
                cx.p.next_token();
                return Ok(DefArg::Setof(cx.data_type()?));
            }
            let next = cx.p.peek_nth_token(1);
            let ends = matches!(next.token, Token::Comma | Token::RParen | Token::EOF);
            if ends && RESERVED_DEF_WORDS.contains(&lower.as_str()) {
                cx.p.next_token();
                return Ok(DefArg::Keyword(lower));
            }
        }
    // A `Typename` whose type modifiers are expressions (`balkifnull(int8, int4)`, the function form
    // some options take): PG's grammar accepts any expression list there, and the name is all that
    // the option reads (`defGetQualifiedName`, `typenameTypeId`), so the expressions are parsed and
    // not kept. Numeric and string modifiers stay type modifiers.
    if let Token::Word(_) = t.token {
        let modifiers_are_expressions = matches!(cx.p.peek_nth_token(1).token, Token::LParen)
            && !matches!(cx.p.peek_nth_token(2).token, Token::Number(..) | Token::SingleQuotedString(_));
        if modifiers_are_expressions {
            let name = cx.object_name()?;
            cx.expect_token(&Token::LParen)?;
            loop {
                cx.expr()?;
                if !cx.token(&Token::Comma) {
                    break;
                }
            }
            cx.expect_token(&Token::RParen)?;
            return Ok(DefArg::Type(DataType::Custom(name, Vec::new())));
        }
    }
    Ok(DefArg::Type(cx.data_type()?))
}

/// `[IN|OUT|INOUT|VARIADIC] [name] type`, ending before `,`, `)` or `ORDER`.
fn func_arg(cx: &mut Cx<'_>) -> Result<OperateFunctionArg> {
    let mode = if cx.word("INOUT") {
        Some(ArgMode::InOut)
    } else if cx.word("IN") {
        if cx.word("OUT") { Some(ArgMode::InOut) } else { Some(ArgMode::In) }
    } else if cx.word("OUT") {
        Some(ArgMode::Out)
    } else if cx.word("VARIADIC") {
        Some(ArgMode::Variadic)
    } else {
        None
    };
    let first = cx.data_type()?;
    let ends = |cx: &Cx<'_>| matches!(cx.peek().token, Token::Comma | Token::RParen) || at_word(cx, "ORDER");
    let (name, data_type) = if ends(cx) {
        (None, first)
    } else {
        let id = match &first {
            DataType::Custom(obj, mods) if mods.is_empty() => match obj.0.as_slice() {
                [ObjectNamePart::Identifier(id)] => id.clone(),
                _ => return Err(cx.fail_here()),
            },
            _ => return Err(cx.fail_here()),
        };
        (Some(id), cx.data_type()?)
    };
    Ok(OperateFunctionArg { mode, name, data_type, default_expr: None })
}

/// `aggr_arg`: a `func_arg` whose mode is IN or VARIADIC (or none).
fn aggr_arg(cx: &mut Cx<'_>) -> Result<OperateFunctionArg> {
    let pos = pos_here(cx);
    let a = func_arg(cx)?;
    if matches!(a.mode, Some(ArgMode::Out) | Some(ArgMode::InOut)) {
        let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "aggregates cannot have output arguments");
        return Err(match pos {
            Some(p) => e.with_position(p),
            None => e,
        });
    }
    Ok(a)
}

/// `aggr_args`.
fn aggr_args(cx: &mut Cx<'_>) -> Result<AggrArgs> {
    cx.expect_token(&Token::LParen)?;
    if cx.token(&Token::Mul) {
        cx.expect_token(&Token::RParen)?;
        return Ok(AggrArgs { args: Vec::new(), order_by_at: -1, star: true });
    }
    if cx.word("ORDER") {
        cx.expect_word("BY")?;
        let args = cx.comma_list(aggr_arg)?;
        cx.expect_token(&Token::RParen)?;
        return Ok(AggrArgs { args, order_by_at: 0, star: false });
    }
    let mut direct = cx.comma_list(aggr_arg)?;
    if cx.word("ORDER") {
        let order_pos = pos_here(cx);
        cx.expect_word("BY")?;
        let ordered = cx.comma_list(aggr_arg)?;
        cx.expect_token(&Token::RParen)?;
        // PG makeOrderedSetArgs.
        let ndirect = direct.len() as i32;
        if let Some(last) = direct.last()
            && last.mode == Some(ArgMode::Variadic) {
                let first_ordered = &ordered[0];
                if ordered.len() != 1
                    || first_ordered.mode != Some(ArgMode::Variadic)
                    || first_ordered.data_type != last.data_type
                {
                    let e = PgError::new(
                        SqlState::SYNTAX_ERROR,
                        "an ordered-set aggregate with a VARIADIC direct argument must have one VARIADIC aggregated argument of the same data type",
                    );
                    return Err(match order_pos {
                        Some(p) => e.with_position(p),
                        None => e,
                    });
                }
                return Ok(AggrArgs { args: direct, order_by_at: ndirect, star: false });
            }
        direct.extend(ordered);
        return Ok(AggrArgs { args: direct, order_by_at: ndirect, star: false });
    }
    cx.expect_token(&Token::RParen)?;
    Ok(AggrArgs { args: direct, order_by_at: -1, star: false })
}

/// `aggregate_with_argtypes`.
fn agg_sig(cx: &mut Cx<'_>) -> Result<AggSig> {
    let pos = pos_here(cx);
    let name = cx.object_name()?;
    let args = aggr_args(cx)?;
    Ok(AggSig { name, args, pos })
}

/// RENAME TO / OWNER TO / SET SCHEMA.
fn alter_act(cx: &mut Cx<'_>, rename: bool, owner: bool, schema: bool) -> Result<AlterAct> {
    if rename && cx.word("RENAME") {
        cx.expect_word("TO")?;
        return Ok(AlterAct::Rename(cx.ident()?));
    }
    if owner && cx.word("OWNER") {
        cx.expect_word("TO")?;
        return Ok(AlterAct::Owner(role_spec(cx)?));
    }
    if schema && cx.word("SET") {
        cx.expect_word("SCHEMA")?;
        return Ok(AlterAct::SetSchema(cx.ident()?));
    }
    Err(cx.fail_here())
}

// ------------------------------------------------------------------------------------------------
// foreign data objects

/// ALTER [FOREIGN] TABLE with an `OPTIONS (...)` action, on the table or after a column name.
pub(super) fn alters_table_options(tokens: &[TokenWithSpan]) -> bool {
    let sig: Vec<&TokenWithSpan> = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let is = |k: usize, w: &str| sig.get(k).is_some_and(|t| is_word(t, w));
    if !is(0, "ALTER") || !(is(1, "TABLE") || (is(1, "FOREIGN") && is(2, "TABLE"))) {
        return false;
    }
    // OPTIONS starts an action, or follows the column of `ALTER [COLUMN] name`. Elsewhere it is a name: a
    // function in a default or USING expression, the type of an added column, and so on.
    let indexed: Vec<usize> = (0..tokens.len()).filter(|&i| !matches!(tokens[i].token, Token::Whitespace(_))).collect();
    let first = crate::foreign_table::first_alter_action(tokens, &indexed);
    let mut start = first;
    let mut depth = 0i32;
    for k in first..sig.len() {
        match &sig[k].token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Comma if depth == 0 => start = k + 1,
            Token::Word(_) if depth == 0 && is(k, "OPTIONS") => {
                let after_column = is(start, "ALTER")
                    && (k == start + 2 && !is(start + 1, "COLUMN") || k == start + 3 && is(start + 1, "COLUMN"));
                if (k == start || after_column) && sig.get(k + 1).is_some_and(|t| t.token == Token::LParen) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

pub(super) fn server_clause(cx: &mut Cx<'_>) -> Result<(Ident, Vec<OptionElem>)> {
    cx.expect_word("SERVER")?;
    let server = cx.ident()?;
    let options = create_options(cx)?;
    cx.finish()?;
    Ok((server, options))
}

/// The actions of ALTER [FOREIGN] TABLE when one of them is OPTIONS.
fn alter_table_options(cx: &mut Cx<'_>, foreign: bool) -> Result<ForeignStmt> {
    let if_exists = parse_if_exists(cx)?;
    cx.word("ONLY");
    let table = cx.object_name()?;
    cx.token(&Token::Mul);
    let actions = cx.comma_list(|c| {
        if at_word(c, "OPTIONS") {
            return Ok((None, alter_options(c)?));
        }
        if !c.word("ALTER") {
            return Err(PgError::unimplemented("SQL-14", "ALTER FOREIGN TABLE with OPTIONS and other actions"));
        }
        c.word("COLUMN");
        let column = c.ident()?;
        if !at_word(c, "OPTIONS") {
            return Err(PgError::unimplemented("SQL-14", "ALTER FOREIGN TABLE with OPTIONS and other actions"));
        }
        Ok((Some(column), alter_options(c)?))
    })?;
    Ok(ForeignStmt::TableOptions { foreign, if_exists, table, actions })
}

/// `IMPORT FOREIGN SCHEMA`.
fn is_import_foreign_schema(h: &[String]) -> bool {
    let at = |i: usize, w: &str| h.get(i).is_some_and(|x| x == w);
    at(0, "IMPORT") && at(1, "FOREIGN") && at(2, "SCHEMA")
}

/// `IMPORT FOREIGN SCHEMA remote [LIMIT TO (..) | EXCEPT (..)] FROM SERVER server INTO local [OPTIONS (..)]`.
fn parse_import_foreign_schema(cx: &mut Cx<'_>) -> Result<ForeignStmt> {
    cx.expect_word("IMPORT")?;
    cx.expect_word("FOREIGN")?;
    cx.expect_word("SCHEMA")?;
    let remote_schema = cx.ident()?;
    let names = |cx: &mut Cx<'_>| -> Result<Vec<Ident>> {
        cx.expect_token(&Token::LParen)?;
        let names = cx.comma_list(|c| c.ident())?;
        cx.expect_token(&Token::RParen)?;
        Ok(names)
    };
    let limit = if cx.word("LIMIT") {
        cx.expect_word("TO")?;
        ImportLimit::Only(names(cx)?)
    } else if cx.word("EXCEPT") {
        ImportLimit::Except(names(cx)?)
    } else {
        ImportLimit::All
    };
    cx.expect_word("FROM")?;
    cx.expect_word("SERVER")?;
    let server = cx.ident()?;
    cx.expect_word("INTO")?;
    let local_schema = cx.ident()?;
    let options = create_options(cx)?;
    Ok(ForeignStmt::ImportSchema { server, remote_schema, limit, local_schema, options })
}

fn parse_foreign_object(cx: &mut Cx<'_>) -> Result<ForeignStmt> {
    let create = cx.word("CREATE");
    let alter = !create && cx.word("ALTER");
    if alter && cx.word("TABLE") {
        return alter_table_options(cx, false);
    }
    if !create && !alter {
        cx.expect_word("DROP")?;
    }
    if cx.word("USER") {
        cx.expect_word("MAPPING")?;
        let if_not_exists = create && if_not_exists(cx)?;
        let if_exists = !create && !alter && parse_if_exists(cx)?;
        cx.expect_word("FOR")?;
        let user = mapping_user(cx)?;
        cx.expect_word("SERVER")?;
        let server = cx.ident()?;
        return Ok(if create {
            ForeignStmt::CreateMapping { if_not_exists, user, server, options: create_options(cx)? }
        } else if alter {
            ForeignStmt::AlterMapping { user, server, options: alter_options(cx)? }
        } else {
            ForeignStmt::DropMapping { if_exists, user, server }
        });
    }
    let server = cx.word("SERVER");
    if !server {
        cx.expect_word("FOREIGN")?;
        if alter && cx.word("TABLE") {
            return alter_table_options(cx, true);
        }
        cx.expect_word("DATA")?;
        cx.expect_word("WRAPPER")?;
    }
    if !create && !alter {
        let if_exists = parse_if_exists(cx)?;
        let names = cx.comma_list(|c| c.ident())?;
        return Ok(ForeignStmt::Drop { server, if_exists, names, cascade: parse_drop_behavior(cx) });
    }
    if create && server {
        let if_not_exists = if_not_exists(cx)?;
        let name = cx.ident()?;
        let server_type = if cx.word("TYPE") { Some(sconst(cx)?) } else { None };
        let version = server_version(cx)?.flatten();
        cx.expect_word("FOREIGN")?;
        cx.expect_word("DATA")?;
        cx.expect_word("WRAPPER")?;
        let wrapper = cx.ident()?;
        let options = create_options(cx)?;
        return Ok(ForeignStmt::CreateServer { if_not_exists, name, server_type, version, wrapper, options });
    }
    let name = cx.ident()?;
    if alter && (at_word(cx, "RENAME") || at_word(cx, "OWNER")) {
        return Ok(ForeignStmt::Alter { server, name, action: alter_act(cx, true, true, false)? });
    }
    if server {
        let version = server_version(cx)?;
        let options = if version.is_none() || at_word(cx, "OPTIONS") { alter_options(cx)? } else { Vec::new() };
        return Ok(ForeignStmt::AlterServer { name, version, options });
    }
    let functions = wrapper_functions(cx)?;
    let options = if create {
        create_options(cx)?
    } else if functions.is_empty() || at_word(cx, "OPTIONS") {
        alter_options(cx)?
    } else {
        Vec::new()
    };
    Ok(ForeignStmt::Wrapper { create, name, functions, options })
}

/// gram.y `auth_ident`: a role specification, or `USER` for the current one.
fn mapping_user(cx: &mut Cx<'_>) -> Result<Ident> {
    let t = cx.peek();
    if cx.word("USER") {
        return Ok(Ident { value: "CURRENT_USER".to_string(), quote_style: None, span: t.span });
    }
    role_spec(cx)
}

/// `VERSION 'x' | VERSION NULL`.
fn server_version(cx: &mut Cx<'_>) -> Result<Option<Option<String>>> {
    if !cx.word("VERSION") {
        return Ok(None);
    }
    Ok(Some(if cx.word("NULL") { None } else { Some(sconst(cx)?) }))
}

/// gram.y `fdw_options`.
fn wrapper_functions(cx: &mut Cx<'_>) -> Result<Vec<WrapperFunction>> {
    let mut out = Vec::new();
    loop {
        let pos = pos_here(cx);
        let no = cx.word("NO");
        let validator = if cx.word("VALIDATOR") {
            true
        } else if cx.word("HANDLER") {
            false
        } else if no {
            return Err(cx.fail_here());
        } else {
            return Ok(out);
        };
        let function = if no { None } else { Some(cx.object_name()?) };
        out.push(WrapperFunction { validator, function, pos });
    }
}

/// `[OPTIONS (name 'value', ...)]`.
pub(super) fn create_options(cx: &mut Cx<'_>) -> Result<Vec<OptionElem>> {
    if !cx.word("OPTIONS") {
        return Ok(Vec::new());
    }
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| {
        Ok(OptionElem { action: OptionAction::Add, name: option_name(c)?, value: sconst(c)? })
    })?;
    cx.expect_token(&Token::RParen)?;
    Ok(options)
}

/// `OPTIONS ([ADD | SET | DROP] name ['value'], ...)`.
fn alter_options(cx: &mut Cx<'_>) -> Result<Vec<OptionElem>> {
    cx.expect_word("OPTIONS")?;
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| {
        let first = option_name(c)?;
        // The keywords are option names too: `set 'x'` adds an option called set.
        if let Some(value) = c.string_const() {
            return Ok(OptionElem { action: OptionAction::Add, name: first, value });
        }
        let action = match first.value.to_ascii_uppercase().as_str() {
            "ADD" if first.quote_style.is_none() => OptionAction::Add,
            "SET" if first.quote_style.is_none() => OptionAction::Set,
            "DROP" if first.quote_style.is_none() => OptionAction::Drop,
            _ => return Err(c.fail_here()),
        };
        let name = option_name(c)?;
        let value = if action == OptionAction::Drop { String::new() } else { sconst(c)? };
        Ok(OptionElem { action, name, value })
    })?;
    cx.expect_token(&Token::RParen)?;
    Ok(options)
}

/// gram.y `generic_option_name`, a ColLabel: reserved words are allowed.
fn option_name(cx: &mut Cx<'_>) -> Result<Ident> {
    let t = cx.peek();
    let Token::Word(w) = &t.token else { return Err(cx.fail_at(&t)) };
    cx.p.next_token();
    Ok(Ident { value: w.value.clone(), quote_style: w.quote_style, span: t.span })
}

// ------------------------------------------------------------------------------------------------
// statements

/// `ALTER PUBLICATION name SET (definition) | ADD | DROP | SET objects | RENAME TO | OWNER TO`
/// (gram.y `AlterPublicationStmt`); the leading words are already consumed.
fn parse_alter_publication(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = cx.ident()?;
    let op = if cx.word("SET") {
        if matches!(cx.peek().token, Token::LParen) {
            let options = definition(cx)?;
            return Ok(ExtStmt::AlterPublicationOptions { name, options });
        }
        Some(PubMemberOp::Set)
    } else if cx.word("ADD") {
        Some(PubMemberOp::Add)
    } else if cx.word("DROP") {
        Some(PubMemberOp::Drop)
    } else {
        None
    };
    if let Some(op) = op {
        let items = publication_objects(cx)?;
        cx.finish()?;
        let objects = preprocess_publication_objects(cx, items)?;
        return Ok(ExtStmt::AlterPublicationMembers { name, op, objects });
    }
    let action = alter_act(cx, true, true, false)?;
    Ok(ExtStmt::AlterPublication { name, action })
}

/// One `PublicationObjSpec` as written.
struct PublicationItem {
    start: TokenWithSpan,
    /// `Some(true)` for `TABLES IN SCHEMA`, `Some(false)` for `TABLE`, `None` for a continuation.
    schema: Option<bool>,
    /// `None` for `CURRENT_SCHEMA`.
    name: Option<ObjectName>,
    only: bool,
    star: bool,
    columns: Option<Vec<Ident>>,
    filter: Option<Box<Expr>>,
}

/// A `ColId`: any identifier that is not a reserved word.
fn col_id(cx: &mut Cx<'_>) -> Result<Ident> {
    let t = cx.peek();
    if let Token::Word(w) = &t.token
        && w.quote_style.is_none() && NON_COLID_KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(&w.value)) {
            return Err(cx.fail_at(&t));
        }
    cx.ident()
}

fn publication_objects(cx: &mut Cx<'_>) -> Result<Vec<PublicationItem>> {
    cx.comma_list(|cx| {
        let mut start = cx.peek();
        let schema = if cx.word("TABLE") {
            Some(false)
        } else if cx.word("TABLES") {
            cx.expect_word("IN")?;
            cx.expect_word("SCHEMA")?;
            Some(true)
        } else {
            None
        };
        if schema.is_some() {
            start = cx.peek();
        }
        let mut item =
            PublicationItem { start, schema, name: None, only: false, star: false, columns: None, filter: None };
        // `TABLE CURRENT_SCHEMA` is a syntax error; elsewhere the word means the current schema.
        if schema != Some(false) && cx.word("CURRENT_SCHEMA") {
            if schema == Some(true) {
                return Ok(item);
            }
        } else if schema == Some(true) {
            item.name = Some(ObjectName::from(vec![col_id(cx)?]));
            return Ok(item);
        } else {
            item.only = cx.word("ONLY");
            let parenthesized = item.only && cx.token(&Token::LParen);
            let mut parts = vec![col_id(cx)?];
            while cx.token(&Token::Period) {
                parts.push(cx.ident()?);
            }
            item.name = Some(ObjectName::from(parts));
            if parenthesized {
                cx.expect_token(&Token::RParen)?;
            }
            item.star = !item.only && cx.token(&Token::Mul);
        }
        if cx.token(&Token::LParen) {
            item.columns = Some(cx.comma_list(col_id)?);
            cx.expect_token(&Token::RParen)?;
        }
        if cx.word("WHERE") {
            cx.expect_token(&Token::LParen)?;
            item.filter = Some(Box::new(cx.expr()?));
            cx.expect_token(&Token::RParen)?;
        }
        Ok(item)
    })
}

/// gram.y `preprocess_pubobj_list`: a continuation takes the kind of the item before it.
fn preprocess_publication_objects(cx: &Cx<'_>, items: Vec<PublicationItem>) -> Result<Vec<PublicationObject>> {
    let at = |t: &TokenWithSpan, message: &str| diag::syntax(message, cx.src.pos_of_span(t.span));
    let mut kind = None;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        kind = item.schema.or(kind);
        let Some(schema) = kind else {
            return Err(at(&item.start, "invalid publication object list").with_detail(
                "One of TABLE or TABLES IN SCHEMA must be specified before a standalone table or schema name.",
            ));
        };
        if !schema {
            let Some(name) = item.name else { return Err(at(&item.start, "invalid table name")) };
            out.push(PublicationObject::Table { name, only: item.only, columns: item.columns, filter: item.filter });
            continue;
        }
        if item.filter.is_some() {
            return Err(at(&item.start, "WHERE clause not allowed for schema"));
        }
        if item.columns.is_some() {
            return Err(at(&item.start, "column specification not allowed for schema"));
        }
        match item.name {
            None => out.push(PublicationObject::Schema(None)),
            Some(name) if !item.only && !item.star && name.0.len() == 1 => {
                let ident = name.0.into_iter().next().and_then(|p| p.as_ident().cloned());
                out.push(PublicationObject::Schema(ident));
            }
            Some(_) => return Err(at(&item.start, "invalid schema name")),
        }
    }
    Ok(out)
}

/// `[WITH (definition)]`.
fn with_definition(cx: &mut Cx<'_>) -> Result<Vec<DefElem>> {
    if cx.word("WITH") {
        definition(cx)
    } else {
        Ok(Vec::new())
    }
}

/// `CREATE SUBSCRIPTION name CONNECTION conninfo PUBLICATION names [WITH (definition)]`.
fn parse_create_subscription(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = col_id(cx)?;
    cx.expect_word("CONNECTION")?;
    let conninfo = sconst(cx)?;
    cx.expect_word("PUBLICATION")?;
    let publications = cx.comma_list(|c| c.ident())?;
    let options = with_definition(cx)?;
    Ok(ExtStmt::CreateSubscription { name, conninfo, publications, options })
}

/// gram.y `AlterSubscriptionStmt`, `RenameStmt` and `AlterOwnerStmt` of a subscription.
fn parse_alter_subscription(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = col_id(cx)?;
    let change = if cx.word("CONNECTION") {
        SubscriptionChange::Connection(sconst(cx)?)
    } else if cx.word("REFRESH") {
        cx.expect_word("PUBLICATION")?;
        SubscriptionChange::Refresh(with_definition(cx)?)
    } else if cx.word("ENABLE") {
        SubscriptionChange::Enable(true)
    } else if cx.word("DISABLE") {
        SubscriptionChange::Enable(false)
    } else if cx.word("SKIP") {
        SubscriptionChange::Skip(definition(cx)?)
    } else {
        let add = if cx.word("ADD") {
            Some(Some(true))
        } else if cx.word("DROP") {
            Some(Some(false))
        } else if cx.word("SET") {
            if matches!(cx.peek().token, Token::LParen) {
                let options = definition(cx)?;
                return Ok(ExtStmt::AlterSubscription { name, change: SubscriptionChange::Set(options) });
            }
            Some(None)
        } else {
            None
        };
        match add {
            Some(add) => {
                cx.expect_word("PUBLICATION")?;
                let publications = cx.comma_list(|c| c.ident())?;
                let options = with_definition(cx)?;
                SubscriptionChange::Publications { add, publications, options }
            }
            None => SubscriptionChange::Object(alter_act(cx, true, true, false)?),
        }
    };
    Ok(ExtStmt::AlterSubscription { name, change })
}

/// `CREATE PUBLICATION name [FOR ALL TABLES | FOR objects] [WITH (definition)]`
/// (gram.y `CreatePublicationStmt`); the leading words are already consumed.
fn parse_create_publication(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = cx.ident()?;
    let mut items = None;
    let mut all_tables = false;
    if cx.word("FOR") {
        if cx.word("ALL") {
            cx.expect_word("TABLES")?;
            all_tables = true;
        } else {
            items = Some(publication_objects(cx)?);
        }
    }
    let options = if cx.word("WITH") { definition(cx)? } else { Vec::new() };
    cx.finish()?;
    let members = match items {
        Some(items) => PublicationMembers::Listed(preprocess_publication_objects(cx, items)?),
        None if all_tables => PublicationMembers::AllTables,
        None => PublicationMembers::None,
    };
    Ok(ExtStmt::CreatePublication { name, members, options })
}

/// `CREATE EVENT TRIGGER name ON event [WHEN var IN ('v', ..) [AND ..]] EXECUTE {FUNCTION|PROCEDURE} f()`
/// (gram.y `CreateEventTrigStmt`); the leading words are already consumed.
fn parse_create_event_trigger(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = cx.ident()?;
    cx.expect_word("ON")?;
    let event = cx.ident()?;
    let mut filters = Vec::new();
    if cx.word("WHEN") {
        loop {
            let variable = cx.ident()?;
            cx.expect_word("IN")?;
            cx.expect_token(&Token::LParen)?;
            let values = cx.comma_list(|c| match c.string_const() {
                Some(v) => Ok(v),
                None => Err(c.fail_here()),
            })?;
            cx.expect_token(&Token::RParen)?;
            filters.push((variable, values));
            if !cx.word("AND") {
                break;
            }
        }
    }
    cx.expect_word("EXECUTE")?;
    if !cx.word("FUNCTION") {
        cx.expect_word("PROCEDURE")?;
    }
    let function = cx.object_name()?;
    cx.expect_token(&Token::LParen)?;
    cx.expect_token(&Token::RParen)?;
    Ok(ExtStmt::CreateEventTrigger { name, event, filters, function })
}

/// `ALTER EVENT TRIGGER name {ENABLE [REPLICA|ALWAYS] | DISABLE | OWNER TO r | RENAME TO n}`.
fn parse_alter_event_trigger(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = cx.ident()?;
    let (enabled, action) = if cx.word("ENABLE") {
        let mode = if cx.word("REPLICA") {
            b'R'
        } else if cx.word("ALWAYS") {
            b'A'
        } else {
            b'O'
        };
        (Some(mode), None)
    } else if cx.word("DISABLE") {
        (Some(b'D'), None)
    } else {
        (None, Some(alter_act(cx, true, true, false)?))
    };
    Ok(ExtStmt::AlterEventTrigger { name, enabled, action })
}

fn parse_alter_operator(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let sig = oper_sig(cx)?;
    let action = if cx.word("OWNER") {
        cx.expect_word("TO")?;
        AlterOperatorAction::Owner(role_spec(cx)?)
    } else if cx.word("SET") {
        if cx.word("SCHEMA") {
            AlterOperatorAction::SetSchema(cx.ident()?)
        } else {
            cx.expect_token(&Token::LParen)?;
            let list = cx.comma_list(operator_def_elem)?;
            cx.expect_token(&Token::RParen)?;
            AlterOperatorAction::Set(list)
        }
    } else {
        return Err(cx.fail_here());
    };
    Ok(ExtStmt::AlterOperator { sig, action })
}

/// `operator_def_elem`: `ColLabel = NONE | ColLabel = operator_def_arg | ColLabel`.
fn operator_def_elem(cx: &mut Cx<'_>) -> Result<DefElem> {
    let t = cx.peek();
    let pos = cx.src.pos_of_span(t.span);
    let name = match &t.token {
        Token::Word(w) if op_token_text(cx, &t).is_none() => {
            if w.quote_style.is_some() {
                w.value.clone()
            } else {
                w.value.to_ascii_lowercase()
            }
        }
        _ => return Err(cx.fail_at(&t)),
    };
    cx.p.next_token();
    let (arg, arg_pos) = if cx.token(&Token::Eq) {
        if at_word(cx, "NONE") {
            cx.p.next_token();
            (None, None)
        } else {
            let arg_pos = cx.src.pos_of_span(cx.peek().span);
            (Some(def_arg(cx)?), arg_pos)
        }
    } else {
        (None, None)
    };
    Ok(DefElem { name, arg, pos, arg_pos })
}

fn parse_create_aggregate(cx: &mut Cx<'_>, or_replace: bool, pos: Option<u32>) -> Result<ExtStmt> {
    let name = cx.object_name()?;
    // Old style: `( IDENT = ...`.
    let old_style = matches!(cx.peek().token, Token::LParen)
        && matches!(cx.p.peek_nth_token(1).token, Token::Word(_))
        && matches!(cx.p.peek_nth_token(2).token, Token::Eq);
    if old_style {
        let defs = definition(cx)?;
        return Ok(ExtStmt::CreateAggregate { or_replace, name, args: None, defs, pos });
    }
    let args = aggr_args(cx)?;
    let defs = definition(cx)?;
    Ok(ExtStmt::CreateAggregate { or_replace, name, args: Some(args), defs, pos })
}

/// `opclass_item`.
fn opclass_item(cx: &mut Cx<'_>) -> Result<OpClassItem> {
    let pos = pos_here(cx);
    if cx.word("OPERATOR") {
        let number = iconst(cx)?;
        let op = oper_name(cx)?;
        let args = if matches!(cx.peek().token, Token::LParen) { Some(oper_argtypes(cx)?) } else { None };
        let order_family = if cx.word("FOR") {
            if cx.word("SEARCH") {
                None
            } else {
                cx.expect_word("ORDER")?;
                cx.expect_word("BY")?;
                Some(cx.object_name()?)
            }
        } else {
            None
        };
        return Ok(OpClassItem::Operator { number, op, args, order_family, pos });
    }
    if cx.word("FUNCTION") {
        let number = iconst(cx)?;
        let types = if matches!(cx.peek().token, Token::LParen) {
            cx.p.next_token();
            let list = cx.comma_list(oper_arg)?;
            cx.expect_token(&Token::RParen)?;
            Some(list)
        } else {
            None
        };
        let func = cx.object_name()?;
        let func_args = if cx.token(&Token::LParen) {
            if cx.token(&Token::RParen) {
                Some(Vec::new())
            } else {
                let l = cx.comma_list(func_arg)?;
                cx.expect_token(&Token::RParen)?;
                Some(l)
            }
        } else {
            None
        };
        return Ok(OpClassItem::Function { number, types, func, func_args, pos });
    }
    if cx.word("STORAGE") {
        return Ok(OpClassItem::Storage(cx.data_type()?));
    }
    Err(cx.fail_here())
}

fn parse_create_opclass(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = cx.object_name()?;
    let is_default = cx.word("DEFAULT");
    cx.expect_word("FOR")?;
    cx.expect_word("TYPE")?;
    let for_type = cx.data_type()?;
    cx.expect_word("USING")?;
    let method = cx.ident()?;
    let family = if cx.word("FAMILY") { Some(cx.object_name()?) } else { None };
    cx.expect_word("AS")?;
    let items = cx.comma_list(opclass_item)?;
    Ok(ExtStmt::CreateOpClass { name, is_default, for_type, method, family, items })
}

fn parse_alter_opfamily(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = cx.object_name()?;
    cx.expect_word("USING")?;
    let method = cx.ident()?;
    if cx.word("ADD") {
        let items = cx.comma_list(opclass_item)?;
        return Ok(ExtStmt::AlterOpFamilyAdd { name, method, items });
    }
    if cx.word("DROP") {
        let items = cx.comma_list(|cx| {
            let pos = pos_here(cx);
            let is_operator = if cx.word("OPERATOR") {
                true
            } else {
                cx.expect_word("FUNCTION")?;
                false
            };
            let number = iconst(cx)?;
            cx.expect_token(&Token::LParen)?;
            // `type_list`: `NONE` is a column-name keyword, never a type name.
            let types = cx.comma_list(|c| if at_word(c, "NONE") { Err(c.fail_here()) } else { c.data_type().map(Some) })?;
            cx.expect_token(&Token::RParen)?;
            Ok(OpFamilyDropItem { is_operator, number, types, pos })
        })?;
        return Ok(ExtStmt::AlterOpFamilyDrop { name, method, items });
    }
    let action = alter_act(cx, true, true, true)?;
    Ok(ExtStmt::AlterOpFamily { name, method, action })
}

fn parse_create_cast(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    cx.expect_token(&Token::LParen)?;
    let source = cx.data_type()?;
    cx.expect_word("AS")?;
    let target = cx.data_type()?;
    cx.expect_token(&Token::RParen)?;
    let method = if cx.word("WITHOUT") {
        cx.expect_word("FUNCTION")?;
        CastMethodAst::WithoutFunction
    } else {
        cx.expect_word("WITH")?;
        if cx.word("INOUT") {
            CastMethodAst::Inout
        } else {
            cx.expect_word("FUNCTION")?;
            let FunctionSig { name, args } = function_sig(cx)?;
            CastMethodAst::Function { name, args }
        }
    };
    let context = if cx.word("AS") {
        if cx.word("IMPLICIT") {
            b'i'
        } else {
            cx.expect_word("ASSIGNMENT")?;
            b'a'
        }
    } else {
        b'e'
    };
    Ok(ExtStmt::CreateCast { source, target, method, context })
}

fn function_sig(cx: &mut Cx<'_>) -> Result<FunctionSig> {
    let name = cx.object_name()?;
    let args = if cx.token(&Token::LParen) {
        if cx.token(&Token::RParen) {
            Some(Vec::new())
        } else {
            let l = cx.comma_list(func_arg)?;
            cx.expect_token(&Token::RParen)?;
            Some(l)
        }
    } else {
        None
    };
    Ok(FunctionSig { name, args })
}

/// PG `CreatePLangStmt`, after `CREATE [OR REPLACE]`.
fn parse_create_language(cx: &mut Cx<'_>, or_replace: bool) -> Result<ExtStmt> {
    let trusted = cx.word("TRUSTED");
    cx.word("PROCEDURAL");
    cx.expect_word("LANGUAGE")?;
    let name = match cx.string_const() {
        Some(s) => Ident::with_quote('"', s),
        None => cx.ident()?,
    };
    if !cx.word("HANDLER") {
        // gram.y turns this into CREATE EXTENSION, with OR REPLACE read as IF NOT EXISTS.
        return Ok(ExtStmt::CreateExtension {
            if_not_exists: or_replace,
            name,
            schema: None,
            version: None,
            cascade: false,
        });
    }
    let handler = cx.object_name()?;
    let inline = if cx.word("INLINE") { Some(cx.object_name()?) } else { None };
    let validator = if cx.word("VALIDATOR") {
        Some(cx.object_name()?)
    } else {
        if cx.word("NO") {
            cx.expect_word("VALIDATOR")?;
        }
        None
    };
    Ok(ExtStmt::CreateLanguage { or_replace, trusted, name, handler, inline, validator })
}

/// PG `CreateTransformStmt`, after `CREATE [OR REPLACE] TRANSFORM`: one or two elements, one per
/// direction.
fn parse_create_transform(cx: &mut Cx<'_>, or_replace: bool) -> Result<ExtStmt> {
    cx.expect_word("FOR")?;
    let for_type = cx.data_type()?;
    cx.expect_word("LANGUAGE")?;
    let language = cx.ident()?;
    cx.expect_token(&Token::LParen)?;
    let (mut from_sql, mut to_sql) = (None, None);
    loop {
        let from = from_sql.is_none() && cx.word("FROM");
        if !from && !(to_sql.is_none() && cx.word("TO")) {
            return Err(cx.fail_here());
        }
        cx.expect_word("SQL")?;
        cx.expect_word("WITH")?;
        cx.expect_word("FUNCTION")?;
        let slot = if from { &mut from_sql } else { &mut to_sql };
        *slot = Some(function_sig(cx)?);
        if (from_sql.is_some() && to_sql.is_some()) || !cx.token(&Token::Comma) {
            break;
        }
    }
    cx.expect_token(&Token::RParen)?;
    Ok(ExtStmt::CreateTransform { or_replace, for_type, language, from_sql, to_sql })
}

/// `NonReservedWord_or_Sconst`.
fn word_or_sconst(cx: &mut Cx<'_>) -> Result<String> {
    if let Some(s) = cx.string_const() {
        return Ok(s);
    }
    let t = cx.peek();
    match &t.token {
        Token::Word(w) => {
            let v = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() };
            cx.p.next_token();
            Ok(v)
        }
        _ => Err(cx.fail_at(&t)),
    }
}

fn parse_create_extension(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let if_not_exists = if_not_exists(cx)?;
    let name = cx.ident()?;
    cx.word("WITH");
    let mut schema = None;
    let mut version = None;
    let mut cascade = false;
    loop {
        let t = cx.peek();
        if is_eof(&t) {
            break;
        }
        if cx.word("SCHEMA") {
            if schema.is_some() {
                return Err(super::conflicting(cx, &t));
            }
            schema = Some(cx.ident()?);
        } else if cx.word("VERSION") {
            if version.is_some() {
                return Err(super::conflicting(cx, &t));
            }
            version = Some(word_or_sconst(cx)?);
        } else if cx.word("FROM") {
            let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "CREATE EXTENSION ... FROM is no longer supported");
            return Err(match cx.src.pos_of_span(t.span) {
                Some(p) => e.with_position(p),
                None => e,
            });
        } else if cx.word("CASCADE") {
            if cascade {
                return Err(super::conflicting(cx, &t));
            }
            cascade = true;
        } else {
            return Err(cx.fail_at(&t));
        }
    }
    Ok(ExtStmt::CreateExtension { if_not_exists, name, schema, version, cascade })
}

fn parse_alter_extension(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = cx.ident()?;
    if cx.word("UPDATE") {
        let mut version = None;
        while cx.word("TO") {
            let t = cx.peek();
            if version.is_some() {
                return Err(super::conflicting(cx, &t));
            }
            version = Some(word_or_sconst(cx)?);
        }
        return Ok(ExtStmt::AlterExtensionUpdate { name, version });
    }
    if cx.word("SET") {
        cx.expect_word("SCHEMA")?;
        let schema = cx.ident()?;
        return Ok(ExtStmt::AlterExtensionSchema { name, schema });
    }
    let add = if cx.word("ADD") {
        true
    } else {
        cx.expect_word("DROP")?;
        false
    };
    let t = cx.peek();
    if is_word(&t, "POLICY") { return Err(cx.fail_at(&t)); }
    Ok(ExtStmt::AlterExtensionMember { name, add, object: object_ref(cx)? })
}

/// The object designator of ALTER EXTENSION ADD/DROP and COMMENT ON.
fn object_ref(cx: &mut Cx<'_>) -> Result<ObjectRef> {
    let t = cx.peek();
    let kw = match &t.token {
        Token::Word(w) if w.quote_style.is_none() => w.value.to_ascii_uppercase(),
        _ => return Err(cx.fail_at(&t)),
    };
    cx.p.next_token();
    Ok(match kw.as_str() {
        "TABLE" | "SEQUENCE" | "VIEW" | "INDEX" => ObjectRef::Relation { keyword: kw, name: cx.object_name()? },
        "MATERIALIZED" => {
            cx.expect_word("VIEW")?;
            ObjectRef::Relation { keyword: "MATERIALIZED VIEW".into(), name: cx.object_name()? }
        }
        "FOREIGN" => {
            if cx.word("TABLE") {
                ObjectRef::Relation { keyword: "FOREIGN TABLE".into(), name: cx.object_name()? }
            } else {
                cx.expect_word("DATA")?;
                cx.expect_word("WRAPPER")?;
                named(cx, "FOREIGN DATA WRAPPER")?
            }
        }
        "TYPE" | "DOMAIN" => ObjectRef::Type { keyword: kw, ty: cx.data_type()? },
        "SCHEMA" => ObjectRef::Schema(cx.ident()?),
        "FUNCTION" | "PROCEDURE" | "ROUTINE" => {
            let name = cx.object_name()?;
            let args = if cx.token(&Token::LParen) {
                if cx.token(&Token::RParen) {
                    Some(Vec::new())
                } else {
                    let l = cx.comma_list(func_arg)?;
                    cx.expect_token(&Token::RParen)?;
                    Some(l)
                }
            } else {
                None
            };
            ObjectRef::Routine { keyword: kw, name, args }
        }
        "AGGREGATE" => ObjectRef::Aggregate(agg_sig(cx)?),
        "OPERATOR" => {
            if cx.word("CLASS") {
                let name = cx.object_name()?;
                cx.expect_word("USING")?;
                ObjectRef::OpClass { name, method: cx.ident()? }
            } else if cx.word("FAMILY") {
                let name = cx.object_name()?;
                cx.expect_word("USING")?;
                ObjectRef::OpFamily { name, method: cx.ident()? }
            } else {
                ObjectRef::Operator(oper_sig(cx)?)
            }
        }
        "EVENT" => {
            cx.expect_word("TRIGGER")?;
            ObjectRef::EventTrigger(cx.ident()?)
        }
        "PUBLICATION" => ObjectRef::Publication(cx.ident()?),
        "SUBSCRIPTION" => ObjectRef::Subscription(cx.ident()?),
        "CAST" => {
            cx.expect_token(&Token::LParen)?;
            let source = cx.data_type()?;
            cx.expect_word("AS")?;
            let target = cx.data_type()?;
            cx.expect_token(&Token::RParen)?;
            ObjectRef::Cast { source, target }
        }
        "CONVERSION" => ObjectRef::Conversion(cx.object_name()?),
        "COLLATION" => ObjectRef::Collation(cx.object_name()?),
        "EXTENSION" => ObjectRef::Extension(cx.ident()?),
        "STATISTICS" => ObjectRef::Statistics(cx.object_name()?),
        "POLICY" => {
            let name = cx.ident()?;
            cx.expect_word("ON")?;
            ObjectRef::Policy { name, table: cx.object_name()? }
        }
        "SERVER" => named(cx, "SERVER")?,
        "LANGUAGE" => named(cx, "LANGUAGE")?,
        "TABLESPACE" => ObjectRef::Named { keyword: "TABLESPACE".into(), name: ObjectName::from(vec![cx.ident()?]) },
        "PROCEDURAL" => {
            cx.expect_word("LANGUAGE")?;
            named(cx, "LANGUAGE")?
        }
        "ACCESS" => {
            cx.expect_word("METHOD")?;
            named(cx, "ACCESS METHOD")?
        }
        "TEXT" => {
            cx.expect_word("SEARCH")?;
            if cx.word("DICTIONARY") {
                named(cx, "TEXT SEARCH DICTIONARY")?
            } else if cx.word("CONFIGURATION") {
                named(cx, "TEXT SEARCH CONFIGURATION")?
            } else if cx.word("PARSER") {
                named(cx, "TEXT SEARCH PARSER")?
            } else if cx.word("TEMPLATE") {
                named(cx, "TEXT SEARCH TEMPLATE")?
            } else {
                return Err(cx.fail_here());
            }
        }
        "TRANSFORM" => {
            cx.expect_word("FOR")?;
            let for_type = cx.data_type()?;
            cx.expect_word("LANGUAGE")?;
            ObjectRef::Transform { for_type, language: cx.ident()? }
        }
        "DATABASE" | "ROLE" => ObjectRef::Named { keyword: kw, name: ObjectName::from(vec![cx.ident()?]) },
        _ => return Err(cx.fail_at(&t)),
    })
}

fn named(cx: &mut Cx<'_>, keyword: &str) -> Result<ObjectRef> {
    Ok(ObjectRef::Named { keyword: keyword.into(), name: cx.object_name()? })
}

fn parse_comment(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    cx.expect_word("COMMENT")?;
    cx.expect_word("ON")?;
    let object = object_ref(cx)?;
    cx.expect_word("IS")?;
    let text = if cx.word("NULL") { None } else { Some(sconst(cx)?) };
    cx.finish()?;
    Ok(ExtStmt::Comment { object, text })
}

/// `SecLabelStmt`.
fn parse_security_label(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    cx.expect_word("SECURITY")?;
    cx.expect_word("LABEL")?;
    let provider = if cx.word("FOR") { Some(non_reserved_word_or_sconst(cx)?) } else { None };
    cx.expect_word("ON")?;
    let object = security_label_object(cx)?;
    cx.expect_word("IS")?;
    let label = if cx.word("NULL") { None } else { Some(sconst(cx)?) };
    cx.finish()?;
    Ok(ExtStmt::SecurityLabel { provider, object, label })
}

/// `NonReservedWord_or_Sconst` kept as an identifier (a string constant is a quoted one).
fn non_reserved_word_or_sconst(cx: &mut Cx<'_>) -> Result<Ident> {
    match cx.string_const() {
        Some(s) => Ok(Ident::with_quote('"', s)),
        None => cx.ident(),
    }
}

/// The object designator of SECURITY LABEL, which has its own list of kinds
/// (PG 18.7 `gram.y:7051-7090, 7335-7430`: no OPERATOR, CAST, TRANSFORM or POLICY).
fn security_label_object(cx: &mut Cx<'_>) -> Result<ObjectRef> {
    let t = cx.peek();
    if cx.word("COLUMN") {
        return Ok(ObjectRef::Column(cx.object_name()?));
    }
    if cx.word("LARGE") {
        cx.expect_word("OBJECT")?;
        return Ok(ObjectRef::LargeObject(cx.numeric()?));
    }
    if cx.word("TEXT") {
        cx.expect_word("SEARCH")?;
        if !["PARSER", "DICTIONARY", "TEMPLATE", "CONFIGURATION"].iter().any(|w| cx.word(w)) {
            return Err(cx.fail_here());
        }
        cx.object_name()?;
        return Ok(ObjectRef::Other { keyword: "TEXT SEARCH".into() });
    }
    if cx.word("STATISTICS") {
        cx.object_name()?;
        return Ok(ObjectRef::Other { keyword: "STATISTICS".into() });
    }
    for kw in ["DATABASE", "ROLE", "TABLESPACE"] {
        if cx.word(kw) {
            return Ok(ObjectRef::Named { keyword: kw.into(), name: ObjectName::from(vec![cx.ident()?]) });
        }
    }
    if cx.word("EVENT") {
        cx.expect_word("TRIGGER")?;
        return Ok(ObjectRef::EventTrigger(cx.ident()?));
    }
    if cx.word("PROCEDURAL") {
        cx.expect_word("LANGUAGE")?;
        return Ok(ObjectRef::Named { keyword: "LANGUAGE".into(), name: ObjectName::from(vec![cx.ident()?]) });
    }
    if cx.word("LANGUAGE") {
        return Ok(ObjectRef::Named { keyword: "LANGUAGE".into(), name: ObjectName::from(vec![cx.ident()?]) });
    }
    if cx.word("PUBLICATION") {
        return Ok(ObjectRef::Publication(cx.ident()?));
    }
    if cx.word("SUBSCRIPTION") {
        return Ok(ObjectRef::Subscription(cx.ident()?));
    }
    let named = if cx.word("ACCESS") {
        cx.expect_word("METHOD")?;
        Some("ACCESS METHOD")
    } else if cx.word("SERVER") {
        Some("SERVER")
    } else {
        None
    };
    if let Some(keyword) = named {
        cx.ident()?;
        return Ok(ObjectRef::Other { keyword: keyword.into() });
    }
    // `OPERATOR` (incl. `OPERATOR CLASS` / `OPERATOR FAMILY`), `CAST`, `TRANSFORM` and `POLICY`
    // are not in PG 18.7's `SecLabelStmt` grammar.
    if is_word(&t, "OPERATOR") || is_word(&t, "CAST") || is_word(&t, "TRANSFORM") || is_word(&t, "POLICY") {
        return Err(cx.fail_at(&t));
    }
    object_ref(cx)
}

/// `CREATE ACCESS METHOD name TYPE TABLE|INDEX HANDLER handler` (gram.y `CreateAmStmt`): TYPE, then
/// HANDLER, each required once. Any other type word is a syntax error.
fn parse_create_access_method(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    cx.expect_word("CREATE")?;
    cx.expect_word("ACCESS")?;
    cx.expect_word("METHOD")?;
    let name = cx.ident()?;
    cx.expect_word("TYPE")?;
    let index = if cx.word("TABLE") {
        false
    } else if cx.word("INDEX") {
        true
    } else {
        return Err(cx.fail_here());
    };
    cx.expect_word("HANDLER")?;
    let handler = cx.object_name()?;
    Ok(ExtStmt::CreateAccessMethod { name, index, handler })
}

/// `CreateStatsStmt`, `AlterStatsStmt` and the STATISTICS forms of RENAME / OWNER / SET SCHEMA / DROP.
fn parse_statistics(cx: &mut Cx<'_>, create: bool, drop: bool) -> Result<ExtStmt> {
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
        return Ok(StatsKeyAst::Expr(e));
    }
    // A (qualified) name followed by `(` is a function call; `a.b` alone is not in the grammar.
    let mut n = 1;
    while cx.p.peek_nth_token(n).token == Token::Period {
        n += 2;
    }
    if cx.p.peek_nth_token(n).token == Token::LParen {
        let r = cx.p.parse_prefix();
        return Ok(StatsKeyAst::Expr(cx.lift(r)?));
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

fn parse_ts_dictionary(cx: &mut Cx<'_>, create: bool, drop: bool) -> Result<ExtStmt> {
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

fn parse_ts_support(cx: &mut Cx<'_>, create: bool, drop: bool) -> Result<ExtStmt> {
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

fn parse_ts_config(cx: &mut Cx<'_>, create: bool, drop: bool) -> Result<ExtStmt> {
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
