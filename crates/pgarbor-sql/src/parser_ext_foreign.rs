//! Foreign data objects, publications, subscriptions, and event triggers for [`super`].
use super::super::{is_eof, is_word, parse_drop_behavior, parse_if_exists, role_spec, Cx};
use super::common::{alter_act, at_word, definition, if_not_exists, pos_here, sconst};
use crate::diag;
use crate::ext_stmt::*;
use crate::strict_check::NON_COLID_KEYWORDS;
use pgarbor_catalog::ddl::foreign::OptionAction;
use pgarbor_common::Result;
use sqlparser::ast::{Expr, Ident, ObjectName};
use sqlparser::tokenizer::{Token, TokenWithSpan};

// ------------------------------------------------------------------------------------------------
// foreign data objects

/// ALTER [FOREIGN] TABLE with an `OPTIONS (...)` action, on the table or after a column name.
pub(in super::super) fn alters_table_options(tokens: &[TokenWithSpan]) -> bool {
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

pub(in super::super) fn server_clause(cx: &mut Cx<'_>) -> Result<(Ident, Vec<OptionElem>)> {
    cx.expect_word("SERVER")?;
    let server = cx.ident()?;
    let options = create_options(cx)?;
    cx.finish()?;
    Ok((server, options))
}

/// The actions of ALTER [FOREIGN] TABLE when one of them is OPTIONS.
fn alter_table_options(cx: &mut Cx<'_>, foreign: bool) -> Result<ForeignStmt> {
    let stmt = crate::foreign_alter::alter_table_options(&cx.tokens, cx.src, foreign)?;
    while !is_eof(&cx.peek()) {
        cx.p.next_token();
    }
    Ok(stmt)
}

/// `IMPORT FOREIGN SCHEMA`.
pub(super) fn is_import_foreign_schema(h: &[String]) -> bool {
    let at = |i: usize, w: &str| h.get(i).is_some_and(|x| x == w);
    at(0, "IMPORT") && at(1, "FOREIGN") && at(2, "SCHEMA")
}

/// `IMPORT FOREIGN SCHEMA remote [LIMIT TO (..) | EXCEPT (..)] FROM SERVER server INTO local [OPTIONS (..)]`.
pub(super) fn parse_import_foreign_schema(cx: &mut Cx<'_>) -> Result<ForeignStmt> {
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

pub(super) fn parse_foreign_object(cx: &mut Cx<'_>) -> Result<ForeignStmt> {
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
pub(in super::super) fn create_options(cx: &mut Cx<'_>) -> Result<Vec<OptionElem>> {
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
pub(super) fn parse_alter_publication(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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
pub(super) fn col_id(cx: &mut Cx<'_>) -> Result<Ident> {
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
pub(super) fn parse_create_subscription(cx: &mut Cx<'_>) -> Result<ExtStmt> {
    let name = col_id(cx)?;
    cx.expect_word("CONNECTION")?;
    let conninfo = sconst(cx)?;
    cx.expect_word("PUBLICATION")?;
    let publications = cx.comma_list(|c| c.ident())?;
    let options = with_definition(cx)?;
    Ok(ExtStmt::CreateSubscription { name, conninfo, publications, options })
}

/// gram.y `AlterSubscriptionStmt`, `RenameStmt` and `AlterOwnerStmt` of a subscription.
pub(super) fn parse_alter_subscription(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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
pub(super) fn parse_create_publication(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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
pub(super) fn parse_create_event_trigger(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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
pub(super) fn parse_alter_event_trigger(cx: &mut Cx<'_>) -> Result<ExtStmt> {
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
