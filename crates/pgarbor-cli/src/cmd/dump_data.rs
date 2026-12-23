//! Table data section of `pgarbor dump` (lease CLI-27).
//!
//! [`dump_table_data`] writes the rows of one table to a `std::io::Write` sink using the session that
//! is already inside the dump's REPEATABLE READ transaction.
//!
//! ## INSERT mode (default; works without COPY support)
//! `SELECT <quoted column list> FROM <qualified table>` (generated columns excluded; identity columns
//! included) executed in chunks via `session.simple_query` of the whole result (v1 holds one table's
//! rows in memory; document the limit: tables above 1 GiB of text should use `--copy` once COPY
//! streaming exists). One statement per row:
//! `INSERT INTO s.t (a, b) VALUES (1, 'x');` with identity columns needing
//! `OVERRIDING SYSTEM VALUE` when the column is `GENERATED ALWAYS`.
//! Row order: the executor's natural scan order (the primary key order for index-organized scans is not
//! promised); the dump must reload to an equivalent database, not byte-identical text.
//!
//! ## Literal rendering ([`literal_for`])
//! By type OID of the column: NULL -> `NULL`; bool 16 -> `true`/`false`; int2/int4/int8 (21/23/20),
//! oid 26 -> the digits; float4/float8 (700/701) -> finite values as text output, `NaN`/`Infinity`/
//! `-Infinity` as quoted `'NaN'` etc.; numeric 1700 -> text output (`NaN` quoted); bytea 17 ->
//! `'\x<hex>'`; arrays and every other type -> `quote_literal(text_output)` (the text input function
//! reconverts, with an explicit cast `::typename` only for types whose literal would otherwise be
//! ambiguous: none in v1). Text output comes from `Session::encode_value(.., FormatCode::Text)`.
//!
//! ## COPY mode (`--copy`)
//! `COPY s.t (a, b) FROM stdin;`, then the rows `COPY s.t (a, b) TO STDOUT` sends to the client,
//! then `\.` on its own line. The SELECT above still runs when relations are omitted, to find
//! stored references to them.
//!
//! Returns the number of rows written.
use std::io::Write;

use pgarbor::{ColumnInfo, Datum, FormatCode, Session, StatementResult, TypeId};

use crate::ctx::CliError;
use crate::sql_script::{ItemKind, ScriptItem};

/// What to dump for one table.
// CONTRACT
#[derive(Clone, Debug)]
pub struct TableRef {
    pub schema: String,
    pub name: String,
    /// Column names to dump in attnum order (generated columns already excluded).
    pub columns: Vec<String>,
    /// Names of `GENERATED ALWAYS AS IDENTITY` columns (need OVERRIDING SYSTEM VALUE).
    pub identity_always: Vec<String>,
}

/// A user relation that the dump does not create, so no stored value may name it.
pub struct Omitted {
    pub oid: u32,
    /// Its row type and the array of that type.
    pub types: [u32; 2],
    /// `kind schema.name`, for the refusal.
    pub what: String,
}

/// Write the data of `table` (module docs). `copy` selects COPY mode. Each column that stores a
/// name of an `omitted` relation adds a blocker.
pub fn dump_table_data(
    session: &mut Session,
    table: &TableRef,
    copy: bool,
    omitted: &[Omitted],
    blockers: &mut Vec<String>,
    out: &mut dyn Write,
) -> Result<u64, CliError> {
    let target = format!("{}.{}", crate::cmd::dump::quote_ident(&table.schema)?, crate::cmd::dump::quote_ident(&table.name)?);
    if table.columns.is_empty() {
        // Without columns a row has no value to write, so each row is a DEFAULT VALUES insert.
        let counted = crate::cmd::dump::text_rows(session, &format!("SELECT count(*) FROM ONLY {target}"))?;
        let first = counted.first().ok_or_else(|| CliError::internal("row count returned no row"))?;
        let count: u64 = crate::cmd::dump::required(first, 0)?.parse().map_err(|_| CliError::internal("invalid row count"))?;
        for _ in 0..count {
            out.write_all(format!("INSERT INTO {target} DEFAULT VALUES;\n").as_bytes()).map_err(|e| CliError::io("write dump data", &e))?;
        }
        return Ok(count);
    }
    let columns = table.columns.iter().map(|c| crate::cmd::dump::quote_ident(c)).collect::<Result<Vec<_>, _>>()?.join(", ");
    if copy && omitted.is_empty() {
        return copy_table_data(session, &target, &columns, out);
    }
    let sql = format!("SELECT {columns} FROM ONLY {target}");
    let outputs = session.simple_query(&sql).map_err(CliError::from)?;
    let mut rows: &[Vec<Datum>] = &[];
    let mut column_info: &[ColumnInfo] = &[];
    for output in &outputs {
        if let StatementResult::Rows { columns, rows: result_rows, .. } = &output.result {
            column_info = columns;
            rows = result_rows;
            break;
        }
    }
    let mut count = 0u64;
    for row in rows {
        if row.len() != column_info.len() || row.len() != table.columns.len() {
            return Err(CliError::internal("dump query returned a row with an unexpected number of columns"));
        }
        let mut values = Vec::with_capacity(row.len());
        for ((col, value), name) in column_info.iter().zip(row).zip(&table.columns) {
            if omitted.is_empty() || matches!(value, Datum::Null) {
                values.push(literal_for(session, col, value)?);
                continue;
            }
            let ty = TypeId { oid: col.type_oid, typmod: col.type_mod };
            let (encoded, relations, types) = session.encode_text_naming(ty, value).map_err(CliError::from)?;
            for o in omitted {
                if relations.contains(&o.oid) || types.iter().any(|t| o.types.contains(t)) {
                    blockers.push(format!("{}.{} (table): column {} stores a reference to {}, which the dump excludes",
                        crate::cmd::dump::quote_ident(&table.schema)?, crate::cmd::dump::quote_ident(&table.name)?, crate::cmd::dump::quote_ident(name)?, o.what));
                }
            }
            values.push(literal_from_bytes(col.type_oid, encoded)?);
        }
        if copy {
            continue;
        }
        let overriding = if table.identity_always.is_empty() { "" } else { " OVERRIDING SYSTEM VALUE" };
        let statement = format!("INSERT INTO {}.{} ({columns}){overriding} VALUES ({});\n",
            crate::cmd::dump::quote_ident(&table.schema)?, crate::cmd::dump::quote_ident(&table.name)?, values.join(", "));
        out.write_all(statement.as_bytes()).map_err(|e| CliError::io("write dump data", &e))?;
        count += 1;
    }
    if copy {
        return copy_table_data(session, &target, &columns, out);
    }
    Ok(count)
}

/// One COPY block; nothing is written for an empty table.
fn copy_table_data(session: &mut Session, target: &str, columns: &str, out: &mut dyn Write) -> Result<u64, CliError> {
    let text = format!("COPY {target} ({columns}) TO STDOUT");
    let item = ScriptItem { kind: ItemKind::Statement, text, line: 1, index: 0 };
    let channel = crate::copy_io::install(session, &item);
    let result = session.simple_query(&item.text);
    session.set_copy_channel(None);
    result.map_err(CliError::from)?;
    let data = channel.take();
    if data.is_empty() {
        return Ok(0);
    }
    // Text format escapes every newline inside a value, so each line is one row.
    let rows = data.iter().filter(|b| **b == b'\n').count() as u64;
    for part in [format!("COPY {target} ({columns}) FROM stdin;\n").as_bytes(), &data, b"\\.\n"] {
        out.write_all(part).map_err(|e| CliError::io("write dump data", &e))?;
    }
    Ok(rows)
}

/// SQL literal for one value (module docs).
pub fn literal_for(session: &Session, col: &ColumnInfo, value: &Datum) -> Result<String, CliError> {
    if matches!(value, Datum::Null) {
        return Ok("NULL".to_owned());
    }
    let encoded = session.encode_value(TypeId { oid: col.type_oid, typmod: col.type_mod }, value, FormatCode::Text)
        .map_err(CliError::from)?;
    literal_from_bytes(col.type_oid, encoded)
}

fn literal_from_bytes(oid: u32, encoded: Option<Vec<u8>>) -> Result<String, CliError> {
    let encoded = encoded.ok_or_else(|| CliError::internal("non-NULL value encoded as SQL NULL"))?;
    let text = std::str::from_utf8(&encoded).map_err(|_| CliError::internal("text value encoding was not UTF-8"))?;
    Ok(literal_from_text(oid, Some(text)))
}

fn literal_from_text(oid: u32, text: Option<&str>) -> String {
    let Some(text) = text else { return "NULL".to_owned(); };
    match oid {
        16 => match text { "t" | "true" => "true".to_owned(), _ => "false".to_owned() },
        21 | 23 | 20 | 26 => text.to_owned(),
        700 | 701 | 1700 if matches!(text, "NaN" | "Infinity" | "-Infinity") => quote_literal_text(text),
        // A bare `-0` is read as the negation of the integer 0, which has no sign to keep.
        700 | 701 if text == "-0" => quote_literal_text(text),
        700 | 701 | 1700 => text.to_owned(),
        17 if text.starts_with("\\x") => format!("'{}'", text.replace('\'', "''")),
        _ => quote_literal_text(text),
    }
}

fn quote_literal_text(text: &str) -> String {
    let escaped = text.contains(['\\', '\n', '\r']);
    let mut out = String::with_capacity(text.len() + if escaped { 3 } else { 2 });
    if escaped {
        out.push('E');
    }
    out.push('\'');
    for c in text.chars() {
        match c {
            '\'' => out.push_str("''"),
            '\\' if escaped => out.push_str("\\\\"),
            '\n' if escaped => out.push_str("\\n"),
            '\r' if escaped => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::literal_from_text;

    #[test]
    fn renders_scalar_literals() {
        assert_eq!(literal_from_text(23, Some("42")), "42");
        assert_eq!(literal_from_text(16, Some("t")), "true");
        assert_eq!(literal_from_text(23, None), "NULL");
        assert_eq!(literal_from_text(701, Some("NaN")), "'NaN'");
        assert_eq!(literal_from_text(700, Some("-0")), "'-0'");
        assert_eq!(literal_from_text(701, Some("-0.5")), "-0.5");
        assert_eq!(literal_from_text(701, Some("Infinity")), "'Infinity'");
        assert_eq!(literal_from_text(1700, Some("1.25")), "1.25");
        assert_eq!(literal_from_text(1700, Some("Infinity")), "'Infinity'");
        assert_eq!(literal_from_text(17, Some("\\x00ff")), "'\\x00ff'");
        assert_eq!(literal_from_text(25, Some("it's \\")), r"E'it''s \\'");
        assert_eq!(literal_from_text(25, Some("line1\nline2\r; ' \\")), r"E'line1\nline2\r; '' \\'");
    }
}
