//! Hand parser for the trigger and event-trigger statements, a child module of `parser_extra` so it
//! shares its token cursor `Cx`. Grammar: PostgreSQL 18.6 `gram.y` (`CreateTrigStmt`,
//! `CreateEventTrigStmt`, `AlterEventTrigStmt`, and the TRIGGER forms of `RenameStmt`,
//! `AlterObjectDependsStmt`, `AlterOwnerStmt`, `DropStmt` and `CommentStmt`).
use super::{is_word, parse_drop_behavior, parse_if_exists, role_spec, Cx};
use crate::diag;
use crate::trigger_stmt::*;
use pgarbor_catalog::model::{TriggerEnabled, TriggerEvent, TriggerTiming};
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{Ident, ObjectName};
use sqlparser::tokenizer::{Token, TokenWithSpan};

/// Does this chunk belong to this parser?
pub(super) fn is_trigger_statement(tokens: &[TokenWithSpan]) -> bool {
    let h = super::head_words(tokens);
    let at = |i: usize, w: &str| h.get(i).is_some_and(|x| x == w);
    let i = if at(0, "COMMENT") && at(1, "ON") { 2 } else { 1 };
    let verb = i == 2 || at(0, "CREATE") || at(0, "ALTER") || at(0, "DROP");
    let constraint = at(0, "CREATE") && at(1, "CONSTRAINT") && at(2, "TRIGGER");
    verb && (at(i, "TRIGGER") || (at(i, "EVENT") && at(i + 1, "TRIGGER")) || constraint)
}

pub(super) fn parse(cx: &mut Cx<'_>) -> Result<TriggerStmt> {
    let start = cx.peek();
    let stmt = if cx.word("CREATE") {
        let or_replace = cx.word("OR");
        if or_replace {
            cx.expect_word("REPLACE")?;
        }
        if !or_replace && cx.word("EVENT") {
            create_event(cx)?
        } else {
            create(cx, or_replace, &start)?
        }
    } else if cx.word("ALTER") {
        if cx.word("EVENT") { alter_event(cx)? } else { alter(cx)? }
    } else if cx.word("DROP") {
        if cx.word("EVENT") {
            cx.expect_word("TRIGGER")?;
            let if_exists = parse_if_exists(cx)?;
            let names = cx.comma_list(|c| c.ident())?;
            TriggerStmt::DropEvent { if_exists, names, cascade: parse_drop_behavior(cx) }
        } else {
            cx.expect_word("TRIGGER")?;
            let if_exists = parse_if_exists(cx)?;
            let (name, table) = name_on_table(cx)?;
            TriggerStmt::Drop { if_exists, name, table, cascade: parse_drop_behavior(cx) }
        }
    } else {
        cx.expect_word("COMMENT")?;
        cx.expect_word("ON")?;
        if cx.word("EVENT") {
            cx.expect_word("TRIGGER")?;
            let name = cx.ident()?;
            TriggerStmt::CommentEvent { name, comment: comment_text(cx)? }
        } else {
            cx.expect_word("TRIGGER")?;
            let (name, table) = name_on_table(cx)?;
            TriggerStmt::Comment { name, table, comment: comment_text(cx)? }
        }
    };
    cx.finish()?;
    Ok(stmt)
}

fn name_on_table(cx: &mut Cx<'_>) -> Result<(Ident, ObjectName)> {
    let name = cx.ident()?;
    cx.expect_word("ON")?;
    Ok((name, cx.object_name()?))
}

fn comment_text(cx: &mut Cx<'_>) -> Result<Option<String>> {
    cx.expect_word("IS")?;
    if cx.word("NULL") {
        return Ok(None);
    }
    cx.string_const().map(Some).ok_or_else(|| cx.fail_here())
}

fn alter(cx: &mut Cx<'_>) -> Result<TriggerStmt> {
    cx.expect_word("TRIGGER")?;
    let (name, table) = name_on_table(cx)?;
    if cx.word("RENAME") {
        cx.expect_word("TO")?;
        return Ok(TriggerStmt::Rename { name, table, new_name: cx.ident()? });
    }
    let remove = cx.word("NO");
    cx.expect_word("DEPENDS")?;
    cx.expect_word("ON")?;
    cx.expect_word("EXTENSION")?;
    Ok(TriggerStmt::DependsOnExtension { name, table, remove, extension: cx.ident()? })
}

fn alter_event(cx: &mut Cx<'_>) -> Result<TriggerStmt> {
    cx.expect_word("TRIGGER")?;
    let name = cx.ident()?;
    if cx.word("RENAME") {
        cx.expect_word("TO")?;
        return Ok(TriggerStmt::RenameEvent { name, new_name: cx.ident()? });
    }
    if cx.word("OWNER") {
        cx.expect_word("TO")?;
        return Ok(TriggerStmt::EventOwner { name, owner: role_spec(cx)? });
    }
    let mode = if cx.word("DISABLE") {
        TriggerEnabled::Disabled
    } else {
        cx.expect_word("ENABLE")?;
        if cx.word("REPLICA") {
            TriggerEnabled::Replica
        } else if cx.word("ALWAYS") {
            TriggerEnabled::Always
        } else {
            TriggerEnabled::Origin
        }
    };
    Ok(TriggerStmt::EnableEvent { name, mode })
}

fn create_event(cx: &mut Cx<'_>) -> Result<TriggerStmt> {
    cx.expect_word("TRIGGER")?;
    let name = cx.ident()?;
    cx.expect_word("ON")?;
    let event = cx.ident()?;
    let mut filters = Vec::new();
    if cx.word("WHEN") {
        loop {
            let variable = cx.ident()?;
            cx.expect_word("IN")?;
            cx.expect_token(&Token::LParen)?;
            let values = cx.comma_list(|c| c.string_const().ok_or_else(|| c.fail_here()))?;
            cx.expect_token(&Token::RParen)?;
            filters.push(EventFilter { variable, values });
            if !cx.word("AND") {
                break;
            }
        }
    }
    let function = executed_function(cx)?;
    cx.expect_token(&Token::RParen)?;
    Ok(TriggerStmt::CreateEvent { name, event, filters, function })
}

/// `EXECUTE FUNCTION_or_PROCEDURE func_name '('`.
fn executed_function(cx: &mut Cx<'_>) -> Result<ObjectName> {
    cx.expect_word("EXECUTE")?;
    if !cx.word("FUNCTION") {
        cx.expect_word("PROCEDURE")?;
    }
    let name = cx.object_name()?;
    cx.expect_token(&Token::LParen)?;
    Ok(name)
}

fn create(cx: &mut Cx<'_>, or_replace: bool, start: &TokenWithSpan) -> Result<TriggerStmt> {
    let is_constraint = cx.word("CONSTRAINT");
    cx.expect_word("TRIGGER")?;
    let name = cx.ident()?;
    let timing = if cx.word("AFTER") {
        TriggerTiming::After
    } else if is_constraint {
        return Err(cx.fail_here());
    } else if cx.word("BEFORE") {
        TriggerTiming::Before
    } else {
        cx.expect_word("INSTEAD")?;
        cx.expect_word("OF")?;
        TriggerTiming::InsteadOf
    };
    let (events, columns) = events(cx)?;
    cx.expect_word("ON")?;
    let table = cx.object_name()?;
    let mut constraint = None;
    let mut transitions = Vec::new();
    let row;
    if is_constraint {
        let from = if cx.word("FROM") { Some(cx.object_name()?) } else { None };
        let (deferrable, initially_deferred) = constraint_attributes(cx)?;
        constraint = Some(ConstraintClause { from, deferrable, initially_deferred });
        cx.expect_word("FOR")?;
        cx.expect_word("EACH")?;
        cx.expect_word("ROW")?;
        row = true;
    } else {
        if cx.word("REFERENCING") {
            transitions.push(transition(cx)?);
            while is_word(&cx.peek(), "OLD") || is_word(&cx.peek(), "NEW") {
                transitions.push(transition(cx)?);
            }
        }
        row = if cx.word("FOR") {
            cx.word("EACH");
            let row = cx.word("ROW");
            if !row {
                cx.expect_word("STATEMENT")?;
            }
            row
        } else {
            false
        };
    }
    let when = if cx.word("WHEN") {
        cx.expect_token(&Token::LParen)?;
        let e = cx.expr()?;
        cx.expect_token(&Token::RParen)?;
        Some(e)
    } else {
        None
    };
    let function = executed_function(cx)?;
    let args = arguments(cx)?;
    if is_constraint && or_replace {
        return Err(unsupported_at("CREATE OR REPLACE CONSTRAINT TRIGGER is not supported", cx.src.pos_of_span(start.span)));
    }
    Ok(TriggerStmt::Create(Box::new(CreateTrigger {
        or_replace,
        name,
        timing,
        events,
        columns,
        table,
        constraint,
        transitions,
        row,
        when,
        function,
        args,
    })))
}

fn unsupported_at(message: &str, position: Option<u32>) -> PgError {
    PgError { position, ..PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message) }
}

/// PG `TriggerEvents`. A repeated event is reported at the last token the grammar had read: the event
/// itself, or the token after an UPDATE, which it must look at to rule out `OF` or another column.
fn events(cx: &mut Cx<'_>) -> Result<(Vec<TriggerEvent>, Vec<Ident>)> {
    let mut found = Vec::new();
    let mut columns = Vec::new();
    loop {
        let mut last = cx.peek();
        let event = if cx.word("INSERT") {
            TriggerEvent::Insert
        } else if cx.word("DELETE") {
            TriggerEvent::Delete
        } else if cx.word("TRUNCATE") {
            TriggerEvent::Truncate
        } else {
            cx.expect_word("UPDATE")?;
            if cx.word("OF") {
                columns.extend(cx.comma_list(|c| c.ident())?);
            }
            last = cx.peek();
            TriggerEvent::Update
        };
        if found.contains(&event) {
            let near = cx.fail_at(&last);
            let message = near.message.replacen("syntax error", "duplicate trigger events specified", 1);
            return Err(PgError { message, ..near });
        }
        found.push(event);
        if !cx.word("OR") {
            return Ok((found, columns));
        }
    }
}

fn transition(cx: &mut Cx<'_>) -> Result<Transition> {
    let new = cx.word("NEW");
    if !new {
        cx.expect_word("OLD")?;
    }
    let table = cx.word("TABLE");
    if !table {
        cx.expect_word("ROW")?;
    }
    cx.word("AS");
    Ok(Transition { new, table, name: cx.ident()? })
}

/// PG `TriggerFuncArgs`: string constants, numbers and bare words, all passed as text. The grammar's
/// list may start empty, so a leading comma is accepted.
fn arguments(cx: &mut Cx<'_>) -> Result<Vec<String>> {
    let mut args = Vec::new();
    if cx.token(&Token::RParen) {
        return Ok(args);
    }
    cx.token(&Token::Comma);
    loop {
        args.push(argument(cx)?);
        if cx.token(&Token::RParen) {
            return Ok(args);
        }
        cx.expect_token(&Token::Comma)?;
    }
}

fn argument(cx: &mut Cx<'_>) -> Result<String> {
    if let Some(s) = cx.string_const() {
        return Ok(s);
    }
    let t = cx.peek();
    let text = match &t.token {
        Token::Word(w) if w.quote_style.is_none() => w.value.to_lowercase(),
        Token::Word(w) => w.value.clone(),
        // An integer constant is printed back from its value; anything else keeps its spelling.
        Token::Number(n, _) => integer_constant(n).map_or_else(|| n.clone(), |v| v.to_string()),
        _ => return Err(cx.fail_at(&t)),
    };
    cx.p.next_token();
    Ok(text)
}

/// PG `Iconst`: a decimal, `0x`, `0o` or `0b` integer that fits an `int4`.
fn integer_constant(text: &str) -> Option<i32> {
    let digits = text.replace('_', "").to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(rest) = digits.strip_prefix(prefix) {
            return i32::from_str_radix(rest, radix).ok();
        }
    }
    digits.parse().ok()
}

/// PG `ConstraintAttributeSpec` as `processCASbits` accepts it for a trigger:
/// `(deferrable, initially deferred)`.
fn constraint_attributes(cx: &mut Cx<'_>) -> Result<(bool, bool)> {
    let start = cx.src.pos_of_span(cx.peek().span);
    let (mut deferrable, mut deferred, mut enforced) = (None, None, None);
    let (mut not_valid, mut no_inherit) = (false, false);
    fn set(slot: &mut Option<bool>, value: bool) -> bool {
        slot.replace(value).is_none_or(|old| old == value)
    }
    loop {
        let pos = cx.src.pos_of_span(cx.peek().span);
        let consistent = if cx.word("DEFERRABLE") {
            set(&mut deferrable, true)
        } else if cx.word("ENFORCED") {
            set(&mut enforced, true)
        } else if cx.word("INITIALLY") {
            let value = cx.word("DEFERRED");
            if !value {
                cx.expect_word("IMMEDIATE")?;
            }
            set(&mut deferred, value)
        } else if cx.word("NO") {
            cx.expect_word("INHERIT")?;
            no_inherit = true;
            true
        } else if cx.word("NOT") {
            if cx.word("DEFERRABLE") {
                set(&mut deferrable, false)
            } else if cx.word("ENFORCED") {
                set(&mut enforced, false)
            } else {
                cx.expect_word("VALID")?;
                not_valid = true;
                true
            }
        } else {
            break;
        };
        if deferrable == Some(false) && deferred == Some(true) {
            return Err(diag::syntax("constraint declared INITIALLY DEFERRED must be DEFERRABLE", pos));
        }
        if !consistent {
            return Err(diag::syntax("conflicting constraint properties", pos));
        }
    }
    let refused = match enforced {
        _ if not_valid => Some("NOT VALID"),
        _ if no_inherit => Some("NO INHERIT"),
        Some(true) => Some("ENFORCED"),
        Some(false) => Some("NOT ENFORCED"),
        None => None,
    };
    if let Some(what) = refused {
        return Err(unsupported_at(&format!("TRIGGER constraints cannot be marked {what}"), start));
    }
    let deferred = deferred == Some(true);
    Ok((deferrable == Some(true) || deferred, deferred))
}
