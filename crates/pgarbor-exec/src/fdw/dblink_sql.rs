//! `dblink_get_pkey`, `dblink_build_sql_*` and `dblink_current_query`: they look at local tables only.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::text::format::{quote_identifier, quote_literal};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::plfunc::CallOutput;

fn query(cx: &mut ExecContext, sql: &str, args: &[&str]) -> Result<Vec<Vec<Datum>>> {
    let types = vec![TypeId::TEXT; args.len()];
    let values: Vec<Datum> = args.iter().map(|a| Datum::Text((*a).into())).collect();
    let mut results = crate::spi::run_text(cx, sql, &types, &values)?;
    Ok(results.pop().map(|r| r.rows).unwrap_or_default())
}

fn column_text(row: &[Datum], i: usize) -> Option<String> {
    row.get(i).and_then(Datum::as_str).map(str::to_string)
}

/// The relation `name` as SQL writes it, for a role that may read it (PG `get_rel_from_relname`).
fn relation(cx: &mut ExecContext, name: &str) -> Result<String> {
    let rows = query(
        cx,
        "SELECT $1::pg_catalog.regclass::pg_catalog.text, \
         CASE WHEN pg_catalog.has_table_privilege($1::pg_catalog.regclass, 'SELECT') THEN 'y' ELSE 'n' END",
        &[name],
    )?;
    let row = rows.first().ok_or_else(|| PgError::internal("no relation name"))?;
    let shown = column_text(row, 0).unwrap_or_default();
    if column_text(row, 1).as_deref() != Some("y") {
        return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied for table {shown}")));
    }
    Ok(shown)
}

/// The primary key's column names, in key order, without `INCLUDE` columns.
fn primary_key(cx: &mut ExecContext, name: &str) -> Result<Vec<String>> {
    relation(cx, name)?;
    let rows = query(
        cx,
        "SELECT a.attname::pg_catalog.text FROM pg_catalog.pg_index i \
         CROSS JOIN LATERAL pg_catalog.generate_series(1, i.indnkeyatts) AS n \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[n - 1] \
         WHERE i.indrelid = $1::pg_catalog.regclass AND i.indisprimary ORDER BY n",
        &[name],
    )?;
    Ok(rows.iter().filter_map(|r| column_text(r, 0)).collect())
}

fn invalid(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

fn key_values(args: &[Datum], i: usize, which: &str, count: usize) -> Result<Vec<Option<String>>> {
    let array = args.get(i).and_then(Datum::as_array).ok_or_else(|| PgError::internal("dblink: not an array"))?;
    if array.items.len() != count {
        return Err(PgError::new(SqlState(*b"2202E"), format!("{which} key array length must match number of key attributes")));
    }
    Ok(array.items.iter().map(|d| d.as_str().map(str::to_string)).collect())
}

fn literal(value: Option<&str>) -> Result<String> {
    value.map_or_else(|| Ok("NULL".to_string()), quote_literal)
}

fn condition(names: &[String], keys: &[usize], values: &[Option<String>]) -> Result<String> {
    let mut parts = Vec::with_capacity(keys.len());
    for (key, value) in keys.iter().zip(values) {
        let column = names.get(*key).map(String::as_str).unwrap_or_default();
        parts.push(match value {
            Some(v) => format!("{column} = {}", quote_literal(v)?),
            None => format!("{column} IS NULL"),
        });
    }
    Ok(parts.join(" AND "))
}

fn build_sql(cx: &mut ExecContext, symbol: &str, args: &[Datum]) -> Result<CallOutput> {
    let name = args.first().and_then(Datum::as_str).ok_or_else(|| PgError::internal("dblink: no relation"))?;
    let table = relation(cx, name)?;
    let rows = query(
        cx,
        "SELECT attname::pg_catalog.text FROM pg_catalog.pg_attribute \
         WHERE attrelid = $1::pg_catalog.regclass AND attnum > 0 AND NOT attisdropped ORDER BY attnum",
        &[name],
    )?;
    let names = rows.iter().filter_map(|r| column_text(r, 0)).map(|n| quote_identifier(&n)).collect::<Result<Vec<_>>>()?;
    let count = match args.get(2) {
        Some(Datum::Int4(n)) => *n,
        _ => return Err(PgError::internal("dblink: no key count")),
    };
    let count = usize::try_from(count).ok().filter(|n| *n > 0).ok_or_else(|| invalid("number of key attributes must be > 0"))?;
    let attnums = args.get(1).and_then(Datum::as_array).ok_or_else(|| PgError::internal("dblink: not a vector"))?;
    // PG numbers the key columns among those that are not dropped.
    let mut keys = Vec::with_capacity(count);
    for i in 0..count {
        let number = match attnums.items.get(i) {
            Some(Datum::Int2(n)) => usize::try_from(*n).ok(),
            _ => None,
        };
        let number = number.filter(|n| (1..=names.len()).contains(n));
        keys.push(number.ok_or_else(|| invalid(format!("invalid attribute number {}", shown(attnums.items.get(i)))))? - 1);
    }
    if symbol == "dblink_build_sql_delete" {
        let target = key_values(args, 3, "target", count)?;
        return say(format!("DELETE FROM {table} WHERE {}", condition(&names, &keys, &target)?));
    }
    let source = key_values(args, 3, "source", count)?;
    let target = key_values(args, 4, "target", count)?;
    let list = names
        .iter()
        .map(|n| format!("CASE WHEN pg_catalog.num_nulls({n}) = 0 THEN pg_catalog.format('%s', {n}) END"))
        .collect::<Vec<_>>()
        .join(", ");
    let rows = query(cx, &format!("SELECT {list} FROM {table} WHERE {}", condition(&names, &keys, &source)?), &[])?;
    let row = rows.first().ok_or_else(|| PgError::new(SqlState(*b"21000"), "source row not found"))?;
    let mut values = Vec::with_capacity(names.len());
    for i in 0..names.len() {
        values.push(match keys.iter().position(|k| *k == i) {
            Some(key) => literal(target.get(key).and_then(Option::as_deref))?,
            None => literal(column_text(row, i).as_deref())?,
        });
    }
    if symbol == "dblink_build_sql_insert" {
        return say(format!("INSERT INTO {table}({}) VALUES({})", names.join(","), values.join(",")));
    }
    let set = names.iter().zip(&values).map(|(n, v)| format!("{n} = {v}")).collect::<Vec<_>>().join(", ");
    say(format!("UPDATE {table} SET {set} WHERE {}", condition(&names, &keys, &target)?))
}

fn shown(value: Option<&Datum>) -> String {
    match value {
        Some(Datum::Int2(n)) => n.to_string(),
        _ => "0".to_string(),
    }
}

fn say(text: String) -> Result<CallOutput> {
    Ok(CallOutput::Scalar(Datum::Text(text.into())))
}

/// Run `symbol` if it is one of these.
pub(super) fn call(cx: &mut ExecContext, symbol: &str, args: &[Datum]) -> Result<Option<CallOutput>> {
    Ok(Some(match symbol {
        "dblink_get_pkey" => {
            let name = args.first().and_then(Datum::as_str).ok_or_else(|| PgError::internal("dblink: no relation"))?;
            let columns = primary_key(cx, name)?;
            let rows = (1i32..).zip(columns).map(|(i, c)| Datum::Record(vec![Datum::Int4(i), Datum::Text(c.into())].into()));
            CallOutput::Set(rows.collect())
        }
        "dblink_build_sql_insert" | "dblink_build_sql_update" | "dblink_build_sql_delete" => build_sql(cx, symbol, args)?,
        "dblink_current_query" => {
            let rows = query(cx, "SELECT pg_catalog.current_query()", &[])?;
            CallOutput::Scalar(rows.into_iter().next().and_then(|r| r.into_iter().next()).unwrap_or(Datum::Null))
        }
        _ => return Ok(None),
    }))
}
