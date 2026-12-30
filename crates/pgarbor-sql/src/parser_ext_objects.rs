//! Operator/aggregate/opclass/opfamily/cast/language/transform/extension parsers, object
//! references, COMMENT, SECURITY LABEL, and CREATE ACCESS METHOD for [`super`].
use super::super::{conflicting, is_eof, is_word, role_spec, Cx};
use super::common::{
    agg_sig, aggr_args, alter_act, at_word, def_arg, definition, func_arg, iconst,
    if_not_exists, op_token_text, oper_arg, oper_argtypes, oper_name, oper_sig, pos_here, sconst,
};
use crate::ext_stmt::*;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{Ident, ObjectName};
use sqlparser::tokenizer::Token;

pub(super) fn parse_alter_operator(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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

pub(super) fn parse_create_aggregate(cx: &mut Cx<'_>, or_replace: bool, pos: Option<u32>) -> Result<ExtStmt> {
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

pub(super) fn parse_create_opclass(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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

pub(super) fn parse_alter_opfamily(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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

pub(super) fn parse_create_cast(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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
pub(super) fn parse_create_language(cx: &mut Cx<'_>, or_replace: bool) -> Result<ExtStmt> {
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
pub(super) fn parse_create_transform(cx: &mut Cx<'_>, or_replace: bool) -> Result<ExtStmt> {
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

pub(super) fn parse_create_extension(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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
                return Err(conflicting(cx, &t));
            }
            schema = Some(cx.ident()?);
        } else if cx.word("VERSION") {
            if version.is_some() {
                return Err(conflicting(cx, &t));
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
                return Err(conflicting(cx, &t));
            }
            cascade = true;
        } else {
            return Err(cx.fail_at(&t));
        }
    }
    Ok(ExtStmt::CreateExtension { if_not_exists, name, schema, version, cascade })
}

pub(super) fn parse_alter_extension(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = cx.ident()?;
    if cx.word("UPDATE") {
        let mut version = None;
        while cx.word("TO") {
            let t = cx.peek();
            if version.is_some() {
                return Err(conflicting(cx, &t));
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
pub(super) fn object_ref(cx: &mut Cx<'_>) -> Result<ObjectRef> {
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

pub(super) fn parse_comment(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    cx.expect_word("COMMENT")?;
    cx.expect_word("ON")?;
    let object = object_ref(cx)?;
    cx.expect_word("IS")?;
    let text = if cx.word("NULL") { None } else { Some(sconst(cx)?) };
    cx.finish()?;
    Ok(ExtStmt::Comment { object, text })
}

/// `SecLabelStmt`.
pub(super) fn parse_security_label(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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
pub(super) fn parse_create_access_method(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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
