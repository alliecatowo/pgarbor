//! The functions of `dblink`. PG `contrib/dblink/dblink.c`. A session's connections live as long as it.
use std::collections::BTreeMap;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::context::{DateOrder, IntervalStyle};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::Datum;

use super::pq::{Conn, Outcome, Report};
use crate::context::ExecContext;
use crate::eval_cast;
use crate::plfunc::CallOutput;
use crate::runtime::{Executor, Runtime};

struct Link {
    conn: Conn,
    /// `dblink_open` began the remote transaction, and the last `dblink_close` commits it.
    own_transaction: bool,
    cursors: u32,
}

/// What the session holds while a call has its connections.
struct InUse;

#[derive(Default)]
struct Links {
    unnamed: Option<Link>,
    named: BTreeMap<String, Link>,
}

fn not_available(name: Option<&str>) -> PgError {
    let message = match name {
        Some(n) => format!("connection \"{n}\" not available"),
        None => "connection not available".to_string(),
    };
    PgError::new(SqlState(*b"08003"), message)
}

fn take_link<'a>(links: &'a mut Links, name: Option<&str>) -> Result<&'a mut Link> {
    match name {
        Some(n) => links.named.get_mut(n),
        None => links.unnamed.as_mut(),
    }
    .ok_or_else(|| not_available(name))
}

/// PG `dblink_res_error`: raise or report the other server's error.
fn remote_error(cx: &ExecContext, report: &Report, fail: bool, name: Option<&str>, doing: &str) -> Result<()> {
    let code: Option<[u8; 5]> = report.field(b'C').and_then(|c| c.as_bytes().try_into().ok());
    let message = report.field(b'M').unwrap_or("could not obtain message string for remote error");
    let severity = SqlState(code.unwrap_or(*b"08006"));
    let mut error = match fail {
        true => PgError::new(severity, message),
        false => PgError::notice(message),
    };
    error.sqlstate = severity;
    if let Some(detail) = report.field(b'D') {
        error = error.with_detail(detail);
    }
    if let Some(hint) = report.field(b'H') {
        error = error.with_hint(hint);
    }
    if let Some(context) = report.field(b'W') {
        error = error.with_context_line(context);
    }
    let on = match name {
        Some(n) => format!("dblink connection named \"{n}\""),
        None => "unnamed dblink connection".to_string(),
    };
    error = error.with_context_line(format!("{doing} on {on}"));
    if fail {
        return Err(error);
    }
    cx.notice(error);
    Ok(())
}

fn text(args: &[Datum], i: usize) -> Result<&str> {
    args.get(i).and_then(Datum::as_str).ok_or_else(|| PgError::internal("dblink argument is not text"))
}

fn flag(args: &[Datum], i: usize) -> bool {
    !matches!(args.get(i), Some(Datum::Bool(false)))
}

fn say(text: impl Into<String>) -> Result<CallOutput> {
    Ok(CallOutput::Scalar(Datum::Text(text.into().into())))
}

/// Restore `DateOrder` / `IntervalStyle` even if decoding errors or panics.
struct RestoreIoStyles<'a, 'c> {
    cx: &'a mut ExecContext<'c>,
    saved: (DateOrder, IntervalStyle),
}

impl Drop for RestoreIoStyles<'_, '_> {
    fn drop(&mut self) {
        (self.cx.se.io.date_order, self.cx.se.io.interval_style) = self.saved;
    }
}

/// Apply remote `DateStyle` / `IntervalStyle` for the duration of `f` (PG `applyRemoteGucs`).
pub(super) fn with_remote_styles<'c, T>(
    cx: &mut ExecContext<'c>,
    styles: &[(String, String)],
    f: impl FnOnce(&mut ExecContext<'c>) -> Result<T>,
) -> Result<T> {
    let saved = (cx.se.io.date_order, cx.se.io.interval_style);
    for (name, value) in styles {
        if name == "DateStyle" {
            cx.se.io.date_order = match value.rsplit(", ").next() {
                Some("DMY") => DateOrder::Dmy,
                Some("YMD") => DateOrder::Ymd,
                _ => DateOrder::Mdy,
            };
        } else if name == "IntervalStyle" {
            cx.se.io.interval_style = match value.as_str() {
                "sql_standard" => IntervalStyle::SqlStandard,
                "iso_8601" => IntervalStyle::Iso8601,
                "postgres_verbose" => IntervalStyle::PostgresVerbose,
                _ => IntervalStyle::Postgres,
            };
        }
    }
    let guard = RestoreIoStyles { cx, saved };
    f(guard.cx)
}

/// The rows of the other server as the column definition list of the call types them.
/// [`typed_rows`] with the styles of the server the values come from (PG `applyRemoteGucs`).
fn typed_rows(cx: &mut ExecContext, outcome: Outcome, styles: &[(String, String)]) -> Result<Vec<Datum>> {
    with_remote_styles(cx, styles, |cx| convert(cx, outcome))
}

fn convert(cx: &mut ExecContext, outcome: Outcome) -> Result<Vec<Datum>> {
    let columns = cx.stmt.record_desc.clone();
    let columns = columns.ok_or_else(|| {
        PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "function returning record called in context that cannot accept type record")
    })?;
    let rows = match outcome {
        Outcome::Rows { columns: remote, rows } => {
            if remote.len() != columns.len() {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    "remote query result rowtype does not match the specified FROM clause rowtype",
                ));
            }
            rows
        }
        // A command gives its tag as the one column `status`.
        Outcome::Command(tag) => {
            if columns.len() != 1 {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    "remote query result rowtype does not match the specified FROM clause rowtype",
                ));
            }
            vec![vec![Some(tag)]]
        }
        Outcome::Failed(_) => Vec::new(),
    };
    // PG `InputFunctionCall`: a domain's checks run here, while the connection is in use.
    let mut runtime = Runtime::default();
    let mut ex = Executor::new(&mut runtime, cx);
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        ex.check_interrupts()?;
        let mut fields = Vec::with_capacity(row.len());
        for (value, (_, ty)) in row.iter().zip(&columns) {
            let datum = match value {
                Some(v) => pgarbor_types::io::input(&ex.se().io_ctx(), *ty, v)?,
                None => Datum::Null,
            };
            eval_cast::check_domain_input(&mut ex, *ty, &datum).map_err(PgError::from)?;
            fields.push(datum);
        }
        out.push(Datum::Record(fields.into()));
    }
    Ok(out)
}

fn declare_cursor_sql(cursor: &str, sql: &str) -> Result<String> {
    let quoted = quote_identifier(cursor)?;
    Ok(format!("DECLARE {quoted} CURSOR FOR {sql}"))
}

fn fetch_cursor_sql(count: i32, cursor: &str) -> Result<String> {
    let quoted = quote_identifier(cursor)?;
    Ok(format!("FETCH {count} FROM {quoted}"))
}

fn close_cursor_sql(cursor: &str) -> Result<String> {
    let quoted = quote_identifier(cursor)?;
    Ok(format!("CLOSE {quoted}"))
}

fn fetch(cx: &mut ExecContext, links: &mut Links, args: &[Datum]) -> Result<CallOutput> {
    let (name, at) = match args.get(1) {
        Some(Datum::Text(_)) => (Some(text(args, 0)?), 1),
        _ => (None, 0),
    };
    let cursor = text(args, at)?;
    let count = match args.get(at + 1) {
        Some(Datum::Int4(n)) => *n,
        _ => return Err(PgError::internal("dblink_fetch without a count")),
    };
    let fail = flag(args, at + 2);
    let link = take_link(links, name)?;
    let sql = fetch_cursor_sql(count, cursor)?;
    match link.conn.execute(&sql, &|| cx.check_interrupts())? {
        Outcome::Failed(r) => {
            remote_error(cx, &r, fail, name, &format!("while fetching from cursor \"{cursor}\""))?;
            Ok(CallOutput::Set(Vec::new()))
        }
        Outcome::Command(_) => {
            Err(PgError::new(SqlState(*b"34000"), format!("cursor \"{cursor}\" does not exist")))
        }
        rows => Ok(CallOutput::Set(typed_rows(cx, rows, &link.conn.styles)?)),
    }
}

/// `dblink` and `dblink_exec` share how their connection is found.
struct Call<'a> {
    name: Option<&'a str>,
    /// A connection made for this call alone.
    temporary: Option<Conn>,
    sql: &'a str,
    fail: bool,
}

fn call_of<'a>(cx: &ExecContext, links: &Links, args: &'a [Datum]) -> Result<Call<'a>> {
    let (first, sql, fail) = match args {
        [_] => (None, 0, true),
        [_, Datum::Bool(_)] => (None, 0, flag(args, 1)),
        [_, _] => (Some(text(args, 0)?), 1, true),
        _ => (Some(text(args, 0)?), 1, flag(args, 2)),
    };
    let sql = text(args, sql)?;
    let Some(first) = first else {
        if links.unnamed.is_none() {
            return Err(not_available(None));
        }
        return Ok(Call { name: None, temporary: None, sql, fail });
    };
    if links.named.contains_key(first) {
        return Ok(Call { name: Some(first), temporary: None, sql, fail });
    }
    Ok(Call { name: None, temporary: Some(super::connect::open(cx, first)?), sql, fail })
}

fn run(cx: &mut ExecContext, links: &mut Links, symbol: &str, args: &[Datum]) -> Result<CallOutput> {
    match symbol {
        "dblink_connect" => {
            let (name, to) = match args {
                [_] => (None, text(args, 0)?),
                _ => (Some(text(args, 0)?), text(args, 1)?),
            };
            if let Some(n) = name {
                if links.named.contains_key(n) {
                    return Err(PgError::new(SqlState(*b"42710"), "duplicate connection name"));
                }
            }
            let link = Link { conn: super::connect::open(cx, to)?, own_transaction: false, cursors: 0 };
            match name {
                Some(n) => {
                    links.named.insert(n.to_string(), link);
                }
                None => links.unnamed = Some(link),
            }
            say("OK")
        }
        "dblink_disconnect" => {
            let name = if args.is_empty() { None } else { Some(text(args, 0)?) };
            let gone = match name {
                Some(n) => links.named.remove(n),
                None => links.unnamed.take(),
            };
            gone.ok_or_else(|| not_available(name))?;
            say("OK")
        }
        "dblink_record" => {
            let mut call = call_of(cx, links, args)?;
            let conn = match &mut call.temporary {
                Some(c) => c,
                None => &mut take_link(links, call.name)?.conn,
            };
            let outcome = conn.execute(call.sql, &|| cx.check_interrupts())?;
            if let Outcome::Failed(r) = &outcome {
                remote_error(cx, r, call.fail, call.name, "while executing query")?;
                return Ok(CallOutput::Set(Vec::new()));
            }
            Ok(CallOutput::Set(typed_rows(cx, outcome, &conn.styles)?))
        }
        "dblink_exec" => {
            let mut call = call_of(cx, links, args)?;
            let conn = match &mut call.temporary {
                Some(c) => c,
                None => &mut take_link(links, call.name)?.conn,
            };
            match conn.execute(call.sql, &|| cx.check_interrupts())? {
                Outcome::Command(tag) => say(tag),
                Outcome::Failed(r) => {
                    remote_error(cx, &r, call.fail, call.name, "while executing command")?;
                    say("ERROR")
                }
                Outcome::Rows { .. } => {
                    Err(PgError::new(SqlState(*b"2F003"), "statement returning results not allowed"))
                }
            }
        }
        "dblink_open" => {
            // (cursor, sql[, fail]) or (connection, cursor, sql[, fail])
            let (name, at) = match args {
                [_, Datum::Text(_), Datum::Text(_), ..] => (Some(text(args, 0)?), 1),
                _ => (None, 0),
            };
            let (cursor, sql, fail) = (text(args, at)?, text(args, at + 1)?, flag(args, at + 2));
            let stmt = declare_cursor_sql(cursor, sql)?;
            let link = take_link(links, name)?;
            let check = || cx.check_interrupts();
            let started_txn = if link.conn.txn_status == b'I' {
                if let Outcome::Failed(_) = link.conn.execute("BEGIN", &check)? {
                    return Err(PgError::internal("begin error"));
                }
                link.own_transaction = true;
                link.cursors = 0;
                true
            } else {
                false
            };
            match link.conn.execute(&stmt, &check)? {
                Outcome::Failed(r) => {
                    if started_txn && link.cursors == 0 {
                        link.own_transaction = false;
                        let _ = link.conn.execute("ROLLBACK", &|| Ok(()));
                    }
                    remote_error(cx, &r, fail, name, &format!("while opening cursor \"{cursor}\""))?;
                    say("ERROR")
                }
                _ => {
                    if link.own_transaction {
                        link.cursors = link.cursors.saturating_add(1);
                    }
                    say("OK")
                }
            }
        }
        "dblink_close" => {
            let (name, at) = match args {
                [_, Datum::Text(_), ..] => (Some(text(args, 0)?), 1),
                _ => (None, 0),
            };
            let (cursor, fail) = (text(args, at)?, flag(args, at + 1));
            let link = take_link(links, name)?;
            let check = || cx.check_interrupts();
            let stmt = close_cursor_sql(cursor)?;
            if let Outcome::Failed(r) = link.conn.execute(&stmt, &check)? {
                remote_error(cx, &r, fail, name, &format!("while closing cursor \"{cursor}\""))?;
                return say("ERROR");
            }
            if link.own_transaction {
                link.cursors = link.cursors.saturating_sub(1);
                if link.cursors == 0 {
                    link.own_transaction = false;
                    link.conn.execute("COMMIT", &check)?;
                }
            }
            say("OK")
        }
        "dblink_fetch" => fetch(cx, links, args),
        "dblink_send_query" => {
            let name = text(args, 0)?;
            let link = take_link(links, Some(name))?;
            let sent = match link.conn.busy {
                true => Err(PgError::internal("another command is already in progress\n")),
                false => link.conn.send_query(text(args, 1)?, &|| cx.check_interrupts()),
            };
            if let Err(e) = &sent {
                cx.notice(PgError::notice(format!("could not send query: {}", e.message.trim_end())));
            }
            Ok(CallOutput::Scalar(Datum::Int4(i32::from(sent.is_ok()))))
        }
        "dblink_is_busy" => {
            let link = take_link(links, Some(text(args, 0)?))?;
            Ok(CallOutput::Scalar(Datum::Int4(i32::from(link.conn.would_block(&|| cx.check_interrupts())?))))
        }
        "dblink_get_result" => {
            let name = text(args, 0)?;
            let link = take_link(links, Some(name))?;
            match link.conn.result(&|| cx.check_interrupts())? {
                None => Ok(CallOutput::Set(Vec::new())),
                Some(Outcome::Failed(r)) => {
                    remote_error(cx, &r, flag(args, 1), Some(name), "while executing query")?;
                    Ok(CallOutput::Set(Vec::new()))
                }
                Some(outcome) => Ok(CallOutput::Set(typed_rows(cx, outcome, &link.conn.styles)?)),
            }
        }
        "dblink_cancel_query" => {
            let link = take_link(links, Some(text(args, 0)?))?;
            say(link.conn.cancel().err().unwrap_or_else(|| "OK".into()))
        }
        "dblink_error_message" => {
            let link = take_link(links, Some(text(args, 0)?))?;
            let message = link
                .conn
                .last_error
                .strip_prefix("invalid connection string syntax: ")
                .unwrap_or(&link.conn.last_error)
                .trim_end();
            say(if message.is_empty() { "OK" } else { message })
        }
        "dblink_get_connections" => Ok(CallOutput::Scalar(match links.named.is_empty() {
            true => Datum::Null,
            false => pgarbor_catalog::vrel::rowbuild::d::text_array(&links.named.keys().cloned().collect::<Vec<_>>()),
        })),
        "dblink_get_notify" => {
            let name = if args.is_empty() { None } else { Some(text(args, 0)?) };
            let link = take_link(links, name)?;
            link.conn.consume(&|| cx.check_interrupts())?;
            let rows = std::mem::take(&mut link.conn.notifications).into_iter().map(|n| {
                let fields = vec![Datum::Text(n.channel.into()), Datum::Int4(n.pid), Datum::Text(n.payload.into())];
                Datum::Record(fields.into())
            });
            Ok(CallOutput::Set(rows.collect()))
        }
        _ => {
            Err(PgError::unimplemented(super::LEASE, format!("function \"{symbol}\" of dblink")))
        }
    }
}

type ClientSlot = std::sync::Mutex<Option<Box<dyn std::any::Any + Send>>>;

/// Restores session connection state on normal exit, or clears poisoned state on unwind/panic.
struct LinksGuard<'a> {
    slot: &'a ClientSlot,
    links: Option<Box<Links>>,
}

impl Drop for LinksGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let taken = self.links.take();
        if std::thread::panicking() {
            // Never leave `InUse` or a mid-protocol connection behind after a panic.
            *state = None;
            drop(taken);
        } else {
            *state = taken.map(|l| l as Box<dyn std::any::Any + Send>);
        }
    }
}

fn with_session_links<T>(
    slot: &ClientSlot,
    in_use_label: impl FnOnce() -> String,
    f: impl FnOnce(&mut Links) -> Result<T>,
) -> Result<T> {
    // The connections are taken out while one is used, so that waiting holds no lock. What runs inside a
    // call (the input function of a column's domain) finds a mark in their place (PG `remoteConn->busy`).
    let held = {
        let mut state = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.replace(Box::new(InUse))
    };
    let links = match held.map(|h| h.downcast::<Links>()) {
        None => Box::default(),
        Some(Ok(links)) => links,
        Some(Err(other)) => {
            let mut state = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            *state = Some(other);
            return Err(PgError::new(SqlState(*b"55006"), format!("{} is already in use", in_use_label())));
        }
    };
    let mut guard = LinksGuard { slot, links: Some(links) };
    let Some(links_ref) = guard.links.as_deref_mut() else {
        return Err(PgError::internal("dblink links guard lost state"));
    };
    f(links_ref)
}

/// Run the function `symbol` of dblink.
pub(crate) fn call(cx: &mut ExecContext, symbol: &str, args: &[Datum]) -> Result<CallOutput> {
    super::require_host()?;
    if let Some(out) = super::dblink_sql::call(cx, symbol, args)? {
        return Ok(out);
    }
    let session = cx.txn.parallel_reader().map(|t| std::sync::Arc::clone(t.session()));
    let session = session.ok_or_else(|| PgError::unimplemented(super::LEASE, "dblink without a session"))?;
    with_session_links(
        &session.client_state,
        || {
            let name = match (symbol, args) {
                ("dblink_connect", [_]) => None,
                (_, [first, ..]) => first.as_str(),
                _ => None,
            };
            name.map_or_else(|| "connection".to_string(), |n| format!("connection \"{n}\""))
        },
        |links| run(cx, links, symbol, args),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_sql_quotes_identifiers() {
        assert_eq!(declare_cursor_sql("my_cur", "SELECT 1").unwrap(), "DECLARE my_cur CURSOR FOR SELECT 1");
        assert_eq!(fetch_cursor_sql(10, "my_cur").unwrap(), "FETCH 10 FROM my_cur");
        assert_eq!(close_cursor_sql("my_cur").unwrap(), "CLOSE my_cur");

        let hostile = "c; DROP TABLE users; --";
        assert_eq!(
            declare_cursor_sql(hostile, "SELECT 1").unwrap(),
            "DECLARE \"c; DROP TABLE users; --\" CURSOR FOR SELECT 1"
        );
        assert_eq!(
            fetch_cursor_sql(5, hostile).unwrap(),
            "FETCH 5 FROM \"c; DROP TABLE users; --\""
        );
        assert_eq!(
            close_cursor_sql(hostile).unwrap(),
            "CLOSE \"c; DROP TABLE users; --\""
        );

        assert_eq!(
            close_cursor_sql("a\"b").unwrap(),
            "CLOSE \"a\"\"b\""
        );
    }

    #[test]
    fn links_guard_clears_poisoned_state_on_panic_and_preserves_reentrancy_error() {
        let slot: ClientSlot = std::sync::Mutex::new(None);

        // Normal return restores Links so subsequent calls see it.
        with_session_links(&slot, || "connection".into(), |_links| Ok(())).unwrap();
        assert!(slot.lock().unwrap().as_ref().is_some_and(|s| s.is::<Links>()));

        // Re-entrant call sees `InUse` and returns 55006 without clearing the outer marker.
        let err = with_session_links(&slot, || "connection \"c\"".into(), |_links| {
            with_session_links(&slot, || "connection \"c\"".into(), |_| Ok(()))
        })
        .unwrap_err();
        assert_eq!(err.sqlstate, SqlState(*b"55006"));
        assert!(slot.lock().unwrap().as_ref().is_some_and(|s| s.is::<Links>()));

        // Panic mid-command clears `InUse` / poisoned Links so future calls recover cleanly.
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = with_session_links(&slot, || "connection".into(), |_links| -> Result<()> {
                panic!("boom mid-command");
            });
        }));
        assert!(caught.is_err());
        assert!(slot.lock().unwrap().is_none());
        with_session_links(&slot, || "connection".into(), |_links| Ok(())).unwrap();
    }
}
