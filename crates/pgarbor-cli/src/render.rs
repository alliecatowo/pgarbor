//! Rendering statement results for the terminal and for JSON (lease CLI-11). Shared by `exec`,
//! `shell` and `import` (summaries).
//!
//! ## Values to strings
//! A `StatementResult::Rows{columns, rows, ..}` value is rendered with the session's text output:
//! `Session::encode_value(TypeId{oid: col.type_oid, typmod: col.type_mod}, &datum, FormatCode::Text)`
//! -> `Option<Vec<u8>>` -> `String::from_utf8_lossy`; `None` = NULL -> `None` in [`crate::table::Table`].
//!
//! ## Terminal output of one statement ([`print_result`])
//! * `Rows` + `FormatArg::Table`: `table::render_aligned` (numeric columns by
//!   `table::is_numeric_oid`) followed by a blank line is NOT printed (psql prints none).
//! * `Rows` + `Csv`: `table::render_csv`.
//! * `Rows` + `Json`: one JSON array of objects per statement (`[{"col": value, ...}]`, values per
//!   [`datum_to_json`]); duplicate column names keep the last.
//! * `Command{tag}`: the tag on its own line (`INSERT 0 1`), also for `Empty` (nothing printed).
//! * notices: `NOTICE:  message` lines on stderr via `ctx.err` (psql prints `NOTICE:  ` with TWO
//!   spaces; severity text from `PgError::severity.as_str()`), with `DETAIL:  ` / `HINT:  ` lines.
//! * errors ([`print_error`]): `ERROR:  message` (+ `DETAIL:  `, `HINT:  `, and `LINE 1: ...` +
//!   caret line when `position` is set and the statement text is known) on stderr.
//!
//! ## JSON ([`statement_json`] -> [`crate::reports::ExecStatementJson`])
//! Per module docs of that struct. [`datum_to_json`]: by type oid: bool 16 -> `Value::Bool`;
//! int2 21 / int4 23 / int8 20 -> number (int8 beyond 2^53 stays a number: serde_json
//! `arbitrary_precision` keeps it exact); float4 700 / float8 701 -> number when finite else string
//! (`"NaN"`, `"Infinity"`); json 114 / jsonb 3802 -> parsed embedded JSON (on parse failure the
//! string); everything else -> string. NULL -> `Value::Null`.
use pgarbor::{ColumnInfo, FormatCode, Session, StatementOutput, StatementResult, TxnStatus, TypeId};
use pgarbor_common::{PgError, SqlState};
use pgarbor::Datum;

use crate::cli::FormatArg;
use crate::ctx::{CliError, Ctx};
use crate::reports::{ErrorJson, ExecColumnJson, ExecRowsJson, ExecStatementJson};
use crate::display::{self, Display};
use crate::table::{self, Expanded, Table};
use std::io::Write;

use unicode_width::UnicodeWidthChar;

/// Build a [`Table`] from a rows result (module docs "Values to strings").
pub fn rows_to_table(session: &Session, columns: &[ColumnInfo], rows: &[Vec<Datum>]) -> Result<Table, CliError> {
    let mut table = Table { headers: columns.iter().map(|c| c.name.clone()).collect(), rows: Vec::with_capacity(rows.len()), right_align: columns.iter().map(|c| table::is_numeric_oid(c.type_oid)).collect() };
    for row in rows {
        if row.len() != columns.len() { return Err(CliError::internal("row column count does not match result description")); }
        let mut rendered = Vec::with_capacity(row.len());
        for (col, value) in columns.iter().zip(row) {
            let encoded = session.encode_value(TypeId { oid: col.type_oid, typmod: col.type_mod }, value, FormatCode::Text).map_err(CliError::from)?;
            rendered.push(encoded.map(|v| String::from_utf8_lossy(&v).into_owned()));
        }
        table.rows.push(rendered);
    }
    Ok(table)
}

/// One JSON object per row, keyed by column name (module docs, `--format json`). Shared with the
/// shell's `\export`, so both write the same JSON.
pub fn rows_to_json(session: &Session, columns: &[ColumnInfo], rows: &[Vec<Datum>]) -> Result<Vec<serde_json::Value>, CliError> {
    let mut objects = Vec::with_capacity(rows.len());
    for row in rows {
        let mut object = serde_json::Map::new();
        for (col, value) in columns.iter().zip(row) { object.insert(col.name.clone(), datum_to_json(session, col, value)?); }
        objects.push(serde_json::Value::Object(object));
    }
    Ok(objects)
}

/// Print one statement's result and notices (module docs), plain output.
pub fn print_result(ctx: &mut Ctx, session: &Session, out: &StatementOutput, fmt: FormatArg) -> Result<(), CliError> {
    print_result_with(ctx, session, out, fmt, &Display::plain())
}

/// [`print_result`] with the terminal display options of `display` (`\pset`, `\x`, `\a`, pager).
pub fn print_result_with(ctx: &mut Ctx, session: &Session, out: &StatementOutput, fmt: FormatArg, display: &Display) -> Result<(), CliError> {
    ctx.progress_clear();
    print_notices(ctx, &out.notices);
    for result in out.earlier.iter().chain([&out.result]) {
        let text = result_text(session, result, fmt, display)?;
        display::emit_text(ctx, &text, display.pager);
    }
    let _ = ctx.err.flush();
    Ok(())
}

/// Writes notices to the error stream, as the server sent them.
pub fn print_notices(ctx: &mut Ctx, notices: &[PgError]) {
    for notice in notices {
        let severity = severity_label(ctx, notice.severity.as_str());
        let _ = writeln!(ctx.err, "{}{severity}:  {}", ctx.at, notice.message);
        if let Some(detail) = &notice.detail { let _ = writeln!(ctx.err, "DETAIL:  {detail}"); }
        if let Some(hint) = &notice.hint { let _ = writeln!(ctx.err, "{}:  {hint}", hint_label(ctx)); }
    }
}

/// The severity word of a message, colored on a color terminal: `ERROR` (and the worse ones) and
/// `WARNING` as PostgreSQL colors them; other severities stay plain.
fn severity_label(ctx: &Ctx, severity: &str) -> String {
    match severity {
        "ERROR" | "FATAL" | "PANIC" => crate::style::paint(ctx.color_err, crate::style::SGR_ERROR, severity),
        "WARNING" => crate::style::paint(ctx.color_err, crate::style::SGR_WARNING, severity),
        other => other.to_string(),
    }
}

/// The `HINT` label, colored on a color terminal.
fn hint_label(ctx: &Ctx) -> String {
    crate::style::paint(ctx.color_err, crate::style::SGR_HINT, "HINT")
}

/// The stdout lines of one result (empty for `Empty`).
/// The text of one result as it is written: psql's bytes, so a table's own separators and
/// blank lines are kept exactly (a zero record separator ends the text without a newline).
fn result_text(session: &Session, result: &StatementResult, fmt: FormatArg, display: &Display) -> Result<String, CliError> {
    match result {
        StatementResult::Empty => Ok(String::new()),
        StatementResult::Command { tag } => Ok(format!("{tag}\n")),
        StatementResult::Rows { columns, rows, tag } => match fmt {
            FormatArg::Table => {
                let t = rows_to_table(session, columns, rows)?;
                let width = if display.style.expanded == Expanded::Auto || display.style.format == crate::table::Format::Wrapped { display::width_for(display) } else { 0 };
                Ok(with_dml_tag(table::render(&t, &display.style, width)?, tag))
            }
            FormatArg::Csv => {
                let t = rows_to_table(session, columns, rows)?;
                let text = if display.style.psql_csv { table::render_psql_csv(&t, &display.style) } else { table::render_csv(&t)? };
                Ok(with_dml_tag(text, tag))
            }
            FormatArg::Json => {
                let objects = rows_to_json(session, columns, rows)?;
                let value = serde_json::to_string(&objects).map_err(|e| CliError::internal(format!("json serialization failed: {e}")))?;
                Ok(format!("{value}\n"))
            }
        },
    }
}

/// psql prints the command tag after the rows of an INSERT, UPDATE, DELETE or MERGE that has
/// RETURNING (`INSERT 0 1`); the tag of a SELECT is not printed.
fn with_dml_tag(mut text: String, tag: &str) -> String {
    if ["INSERT", "UPDATE", "DELETE", "MERGE"].iter().any(|word| tag.starts_with(word)) {
        text.push_str(tag);
        text.push('\n');
    }
    text
}

/// Print an error for statement text `sql` (module docs).
pub fn print_error(ctx: &mut Ctx, sql: &str, err: &PgError) -> Result<(), CliError> {
    print_error_near(ctx, sql, err, None)
}

/// [`print_error`] for an error of `session`: when the server gave no hint, a missing relation or an
/// unknown setting gets a "did you mean" hint on a terminal (see [`did_you_mean`]).
pub fn print_error_in(ctx: &mut Ctx, session: &mut Session, sql: &str, err: &PgError) -> Result<(), CliError> {
    let near = did_you_mean(session, err);
    print_error_near(ctx, sql, err, near.as_deref())
}

fn print_error_near(ctx: &mut Ctx, sql: &str, err: &PgError, near: Option<&str>) -> Result<(), CliError> {
    ctx.progress_clear();
    ctx.failed = true;
    let severity = severity_label(ctx, err.severity.as_str());
    let _ = writeln!(ctx.err, "{}{severity}:  {}", ctx.at, err.message);
    if let Some((line, caret)) = err.position.and_then(|position| position_lines(sql, position)) {
        let _ = writeln!(ctx.err, "{line}");
        let _ = writeln!(ctx.err, "{}^", " ".repeat(caret));
    }
    if let Some(detail) = &err.detail { let _ = writeln!(ctx.err, "DETAIL:  {detail}"); }
    match (&err.hint, near) {
        (Some(hint), _) => { let _ = writeln!(ctx.err, "{}:  {hint}", hint_label(ctx)); }
        (None, Some(near)) => { let _ = writeln!(ctx.err, "{}:  {near}", hint_label(ctx)); }
        (None, None) => {}
    }
    if let Some(context) = &err.context { let _ = writeln!(ctx.err, "CONTEXT:  {context}"); }
    let _ = ctx.err.flush();
    Ok(())
}

/// "did you mean" for an error that names a missing relation (`relation "x" does not exist`) or an
/// unknown setting (`unrecognized configuration parameter "x"`) and has no server hint: the closest
/// name the session can see, read with one catalog query. Only on a terminal, and not inside a failed
/// transaction (which accepts no query); a failed read gives no suggestion.
pub fn did_you_mean(session: &mut Session, err: &PgError) -> Option<String> {
    if err.hint.is_some() || !crate::suggest::stderr_extras() || session.txn_status() == TxnStatus::Failed {
        return None;
    }
    let (name, schema, names_sql) = if err.message.starts_with("relation \"") && err.sqlstate == SqlState::UNDEFINED_TABLE {
        let quoted = quoted_name(&err.message)?;
        let (schema, relation) = match quoted.rsplit_once('.') { Some((schema, relation)) => (Some(schema), relation), None => (None, quoted) };
        let scope = match schema {
            Some(schema) => format!("n.nspname = '{}'", schema.replace('\'', "''")),
            None => "n.nspname = ANY (current_schemas(false))".to_string(),
        };
        let sql = format!("SELECT string_agg(c.relname, chr(10)) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE {scope} AND c.relkind IN ('r', 'p', 'v', 'm', 'f')");
        (relation, schema, sql)
    } else if err.message.starts_with("unrecognized configuration parameter") && err.sqlstate == SqlState::UNDEFINED_OBJECT {
        (quoted_name(&err.message)?, None, "SELECT string_agg(name, chr(10)) FROM pg_catalog.pg_settings".to_string())
    } else {
        return None;
    };
    let output = session.simple_query_raw(&names_sql);
    if output.error.is_some() { return None; }
    let (columns, rows) = output.statements.iter().find_map(|statement| match &statement.result {
        StatementResult::Rows { columns, rows, .. } => Some((columns, rows)),
        _ => None,
    })?;
    let table = rows_to_table(session, columns, rows).ok()?;
    let listed = table.rows.first()?.first()?.clone()?;
    let candidates: Vec<&str> = listed.lines().collect();
    let near = crate::suggest::closest(name, candidates.as_slice())?;
    let shown = match schema { Some(schema) => format!("{schema}.{near}"), None => near };
    Some(format!("did you mean \"{shown}\"?"))
}

/// The text between the first and last double quote of an error message.
fn quoted_name(message: &str) -> Option<&str> {
    let start = message.find('"')?;
    let end = message.rfind('"')?;
    (end > start).then(|| &message[start + 1..end])
}

/// libpq's `LINE n: ...` of error position `position` (1-based character of `sql`) and the column of
/// the caret under it (`reportErrorPosition`): a line wider than 60 columns is cut around the position.
fn position_lines(sql: &str, position: u32) -> Option<(String, usize)> {
    const SHOWN: usize = 60;
    const RIGHT: usize = 10;
    let at = (position as usize).checked_sub(1)?;
    let chars: Vec<char> = sql.chars().map(|c| if c == '\t' { ' ' } else { c }).collect();
    if at > chars.len() { return None; }
    let breaks = |c: &char| matches!(c, '\n' | '\r');
    let number = 1 + chars[..at].iter().enumerate()
        .filter(|(i, c)| **c == '\n' || **c == '\r' && chars.get(i + 1) != Some(&'\n'))
        .count();
    let mut begin = chars[..at].iter().rposition(breaks).map_or(0, |i| i + 1);
    let mut end = chars[at..].iter().position(breaks).map_or(chars.len(), |i| at + i);
    // Screen column of every character boundary.
    let mut columns = vec![0; chars.len() + 1];
    for (i, c) in chars.iter().enumerate() {
        columns[i + 1] = columns[i] + UnicodeWidthChar::width(*c).unwrap_or(0);
    }
    let (mut cut_left, mut cut_right) = (false, false);
    if columns[end] - columns[begin] > SHOWN {
        if columns[begin] + SHOWN < columns[at] + RIGHT {
            while columns[at] + RIGHT < columns[end] { end -= 1; cut_right = true; }
            while columns[end] - columns[begin] > SHOWN { begin += 1; cut_left = true; }
        } else {
            while columns[end] - columns[begin] > SHOWN { end -= 1; cut_right = true; }
        }
    }
    let dots = |cut: bool| if cut { "..." } else { "" };
    let prefix = format!("LINE {number}: {}", dots(cut_left));
    let caret = prefix.len() + columns[at].saturating_sub(columns[begin]);
    let shown: String = chars[begin..end].iter().collect();
    Some((format!("{prefix}{shown}{}", dots(cut_right)), caret))
}

/// JSON form of one executed statement (success or error).
pub fn statement_json(
    session: &Session,
    index: usize,
    sql: &str,
    outcome: Result<&StatementOutput, &PgError>,
) -> Result<ExecStatementJson, CliError> {
    match outcome {
        Err(e) => Ok(ExecStatementJson { index, sql: sql.to_string(), tag: None, earlier: Vec::new(), columns: None, rows: None, notices: Vec::new(), copy_data: None, error: Some(ErrorJson::from(e)) }),
        Ok(output) => {
            let mut earlier = Vec::with_capacity(output.earlier.len());
            for result in &output.earlier {
                if let StatementResult::Rows { columns, rows, .. } = result { earlier.push(rows_json(session, columns, rows)?); }
            }
            let (tag, columns, rows) = match &output.result {
                StatementResult::Empty => (None, None, None),
                StatementResult::Command { tag } => (Some(tag.clone()), None, None),
                StatementResult::Rows { columns, rows, tag } => {
                    let set = rows_json(session, columns, rows)?;
                    (Some(tag.clone()), Some(set.columns), Some(set.rows))
                }
            };
            Ok(ExecStatementJson { index, sql: sql.to_string(), tag, earlier, columns, rows, notices: output.notices.iter().map(|n| n.message.clone()).collect(), copy_data: None, error: None })
        }
    }
}

fn rows_json(session: &Session, columns: &[ColumnInfo], rows: &[Vec<Datum>]) -> Result<ExecRowsJson, CliError> {
    let names = columns.iter().map(|c| ExecColumnJson { name: c.name.clone(), type_oid: c.type_oid }).collect();
    let mut json_rows = Vec::with_capacity(rows.len());
    for row in rows { let mut values = Vec::with_capacity(row.len()); for (c, v) in columns.iter().zip(row) { values.push(datum_to_json(session, c, v)?); } json_rows.push(values); }
    Ok(ExecRowsJson { columns: names, rows: json_rows })
}

/// One datum as JSON (module docs). `type_oid` is the column's type oid.
pub fn datum_to_json(session: &Session, col: &ColumnInfo, value: &Datum) -> Result<serde_json::Value, CliError> {
    if matches!(value, Datum::Null) { return Ok(serde_json::Value::Null); }
    let encoded = session.encode_value(TypeId { oid: col.type_oid, typmod: col.type_mod }, value, FormatCode::Text).map_err(CliError::from)?;
    let text = String::from_utf8_lossy(encoded.as_deref().unwrap_or_default()).into_owned();
    Ok(json_for_text(col.type_oid, &text))
}

fn json_for_text(oid: u32, text: &str) -> serde_json::Value {
    use serde_json::Value;
    match oid {
        16 => Value::Bool(text == "t" || text == "true"),
        21 | 23 => text.parse::<i64>().ok().map(|n| Value::Number(n.into())).unwrap_or_else(|| Value::String(text.to_string())),
        20 => text.parse::<i64>().ok().map(|n| Value::Number(n.into())).unwrap_or_else(|| Value::String(text.to_string())),
        700 | 701 => match text { "NaN" | "Infinity" | "-Infinity" => Value::String(text.to_string()), _ => text.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or_else(|| Value::String(text.to_string())) },
        114 | 3802 => serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string())),
        _ => Value::String(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_text_values_follow_oid_classes() {
        assert_eq!(json_for_text(16, "t"), serde_json::json!(true));
        assert_eq!(json_for_text(21, "-4"), serde_json::json!(-4));
        assert_eq!(json_for_text(20, "9007199254740993"), serde_json::json!(9007199254740993_i64));
        assert_eq!(json_for_text(701, "Infinity"), serde_json::json!("Infinity"));
        assert_eq!(json_for_text(114, "{\"x\":1}"), serde_json::json!({"x":1}));
        assert_eq!(json_for_text(25, "t"), serde_json::json!("t"));
    }

    #[test]
    fn caret_tracks_multiline_character_position() {
        assert_eq!(position_lines("SELECT\n  λx", 10), Some(("LINE 2:   λx".to_string(), 10)));
        assert_eq!(position_lines("abc", 0), None);
    }

    // libpq shows a tab as one space and counts wide characters as two columns.
    #[test]
    fn caret_follows_shown_columns() {
        assert_eq!(position_lines("\tx", 2), Some(("LINE 1:  x".to_string(), 9)));
        assert_eq!(position_lines("日本x", 3), Some(("LINE 1: 日本x".to_string(), 12)));
        assert_eq!(position_lines("e\u{301}x", 3), Some(("LINE 1: e\u{301}x".to_string(), 9)));
    }

    #[test]
    fn long_lines_are_cut_around_the_position() {
        let sql = format!("{}nope{}", "a".repeat(70), "b".repeat(40));
        let (line, caret) = position_lines(&sql, 71).unwrap_or_default();
        assert_eq!(line, format!("LINE 1: ...{}nope{}...", "a".repeat(50), "b".repeat(6)));
        assert_eq!(caret, 61);
    }
}

/// `StatementResult` helper used by summaries: `Some((rows, tag))` for row results.
pub fn rows_of(r: &StatementResult) -> Option<(&[Vec<Datum>], &str)> {
    match r {
        StatementResult::Rows { rows, tag, .. } => Some((rows.as_slice(), tag.as_str())),
        _ => None,
    }
}
