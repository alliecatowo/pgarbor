//! `DECLARE`, `FETCH`, `MOVE` and `CLOSE` run by a function: the text of a PL/pgSQL `EXECUTE`. The cursors are those of
//! the session, so one declared WITH HOLD in a function is there for the client.
use std::rc::Rc;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::parser::cursor::{self, SimpleStatement};
use pgarbor_sql::binder::plhook::PlVarHook;
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::cursors::{self, Portal, Source};
use crate::spi::{self, SpiResult};

/// The cursor command that `text` is, if it is one and nothing else.
pub(crate) fn parse(cx: &ExecContext, text: &str) -> Result<Option<SimpleStatement>> {
    let word: String = text.trim_start().chars().take_while(char::is_ascii_alphabetic).collect();
    if !["declare", "fetch", "move", "close"].iter().any(|c| word.eq_ignore_ascii_case(c)) {
        return Ok(None);
    }
    // The lexer's warnings: `spi::parse_in_session` gives them when the statement is of another kind.
    let mut parsed = cursor::parse_simple_client(text, spi::lexing(cx), &mut Vec::new())?;
    if parsed.len() > 1 {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement"));
    }
    Ok(parsed.pop().filter(|s| !matches!(s, SimpleStatement::Ordinary(_))))
}

/// The name PG `CreateCommandName` has for `command`.
pub(crate) fn name(command: &SimpleStatement) -> &'static str {
    match command {
        SimpleStatement::Ordinary(_) => "",
        SimpleStatement::Declare { .. } => "DECLARE CURSOR",
        SimpleStatement::Read { moving: false, .. } => "FETCH",
        SimpleStatement::Read { moving: true, .. } => "MOVE",
        SimpleStatement::Close(Some(_)) => "CLOSE CURSOR",
        SimpleStatement::Close(None) => "CLOSE CURSOR ALL",
    }
}

/// Run `command`, whose text is `text`, with the parameters of its `USING`.
pub(crate) fn run(
    cx: &mut ExecContext,
    command: &SimpleStatement,
    text: &str,
    hook: Rc<dyn PlVarHook>,
    using: &[(Datum, TypeId)],
) -> Result<SpiResult> {
    let session = cx.se.services.session_key();
    let txn = cx.txn.txn_id();
    // PG counts the rows of a FETCH here, but not those a MOVE passed.
    let done = |tag: String| SpiResult { tag, ..SpiResult::default() };
    if let SimpleStatement::Close(_) = command {
        crate::spi::restricted_operation(cx, "CLOSE")?;
    }
    match command {
        SimpleStatement::Ordinary(_) => Err(PgError::internal("expected cursor command")),
        SimpleStatement::Declare { name, query, hold, scroll, binary } => {
            // Maintenance code running another user's functions may not leave a query behind to run with other rights.
            if *hold && cx.stmt.security_restricted {
                return Err(PgError::new(
                    SqlState::INSUFFICIENT_PRIVILEGE,
                    "cannot create a cursor WITH HOLD within security-restricted operation",
                ));
            }
            let declared: Vec<TypeId> = using.iter().map(|(_, t)| *t).collect();
            let bound = spi::bind(cx, query, &declared, Some(Rc::clone(&hook)))?;
            // PG starts the cursor without the environment that holds a trigger's transition tables (18.7).
            if let Some(table) = hook.used_transition_table() {
                return Err(PgError::internal(format!("executor could not find named tuplestore \"{table}\"")));
            }
            if !matches!(bound.statement, BoundStatement::Query(_)) {
                return Err(PgError::internal("a cursor was declared for something else than a query"));
            }
            let types = spi::merged_types(&declared, &bound.param_types);
            let mut values: Vec<Datum> = using.iter().map(|(v, _)| v.clone()).collect();
            values.resize(types.len().max(values.len()), Datum::Null);
            let plan = spi::plan(cx, &bound.statement, &types)?;
            if cursors::exists(session, txn, name) {
                return Err(cursors::already_exists(name));
            }
            let backward = plan.as_ref().is_some_and(|p| p.root.supports_backward_scan());
            cx.stmt.cursor_source = None;
            cx.stmt.for_cursor = true;
            let opened = spi::execute_bound(cx, &bound.statement, plan.as_ref(), &types, &values);
            cx.stmt.for_cursor = false;
            let opened = opened?;
            let source = cx.stmt.cursor_source.take().unwrap_or_else(|| Source::rows(opened.rows));
            let mut portal = Portal::new(name, opened.columns, source, scroll.unwrap_or(backward), txn);
            (portal.holdable, portal.binary) = (*hold, *binary);
            (portal.statement, portal.creation_ts) = (text.to_string(), cx.se.statement_ts);
            cursors::open(session, portal)?;
            Ok(done("DECLARE CURSOR".to_string()))
        }
        SimpleStatement::Read { name, direction, moving } => {
            let (direction, count) = cursors::Direction::of(*direction);
            let columns = cursors::with_portal(session, txn, name, |p| Ok(p.columns.clone()))?;
            let (rows, processed) = spi::without_masking(cx, |cx| cursors::fetch(cx, name, direction, count, !moving))?;
            if *moving {
                return Ok(done(format!("MOVE {processed}")));
            }
            Ok(SpiResult { columns, rows, tag: format!("FETCH {processed}"), processed, returns_rows: true })
        }
        SimpleStatement::Close(Some(name)) => {
            cursors::close(session, txn, name)?;
            Ok(done("CLOSE CURSOR".to_string()))
        }
        SimpleStatement::Close(None) => {
            cursors::close_all(session)?;
            Ok(done("CLOSE CURSOR ALL".to_string()))
        }
    }
}
