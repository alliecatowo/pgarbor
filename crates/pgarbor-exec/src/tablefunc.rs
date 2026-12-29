//! The `tablefunc` extension (`tablefunc.c`): `normal_rand`, `crosstab` and `connectby`. The last two
//! run the queries they are given.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use pgarbor_catalog::model::Function;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::plfunc::{composite_fields, CallOutput};
use crate::spi;

type Columns = Vec<(String, TypeId)>;

/// `None` when `f` is not a function of `tablefunc`.
pub(crate) fn call(cx: &mut ExecContext, f: &Function, args: &[Datum]) -> Result<Option<CallOutput>> {
    if !matches!(f.body.as_str(), "normal_rand" | "crosstab" | "crosstab_hash" | "connectby_text" | "connectby_text_serial")
    {
        return Ok(None);
    }
    // Taken before the queries run, which may call other functions.
    let described = cx.stmt.record_desc.take();
    let columns: Option<Columns> = if f.ret == oids::RECORD { described } else { composite_fields(cx, f.ret) };
    let rows = match f.body.as_str() {
        "normal_rand" => normal_rand(cx, args)?,
        "crosstab" => crosstab(cx, text(args, 0)?, f.ret, columns)?,
        "crosstab_hash" => crosstab_by_categories(cx, text(args, 0)?, text(args, 1)?, columns)?,
        _ => connectby(cx, f.body == "connectby_text_serial", args, columns)?,
    };
    Ok(Some(CallOutput::Set(rows)))
}

fn text(args: &[Datum], i: usize) -> Result<&str> {
    args.get(i).and_then(Datum::as_str).ok_or_else(|| PgError::internal("tablefunc argument is not text"))
}

fn int4(args: &[Datum], i: usize) -> Result<i32> {
    match args.get(i) {
        Some(Datum::Int4(n)) => Ok(*n),
        _ => Err(PgError::internal("tablefunc argument is not an integer")),
    }
}

fn normal_rand(cx: &mut ExecContext, args: &[Datum]) -> Result<Vec<Datum>> {
    let count = int4(args, 0)?;
    let (Some(Datum::Float8(mean)), Some(Datum::Float8(deviation))) = (args.get(1), args.get(2)) else {
        return Err(PgError::internal("normal_rand arguments are not double precision"));
    };
    if count < 0 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "number of rows cannot be negative"));
    }
    // PostgreSQL 18.7 `normal_rand` has no hard row-count ceiling; guard only against allocator OOM.
    // PostgreSQL draws these from the backend's own generator, which `setseed` does not set.
    let mut state = RandomState::new().build_hasher().finish();
    let mut uniform = move || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    };
    let count = count as usize;
    let mut rows = Vec::new();
    rows.try_reserve_exact(count).map_err(|_| PgError::new(SqlState(*b"53200"), "out of memory"))?;
    while rows.len() < count {
        cx.check_interrupts()?;
        let (v1, v2, s) = loop {
            let (v1, v2) = (2.0 * uniform() - 1.0, 2.0 * uniform() - 1.0);
            let s = v1 * v1 + v2 * v2;
            if s < 1.0 {
                break (v1, v2, s);
            }
        };
        let scale = if s == 0.0 { 0.0 } else { ((-2.0 * s.ln()) / s).sqrt() };
        rows.push(Datum::Float8(mean + deviation * v1 * scale));
        if rows.len() < count {
            rows.push(Datum::Float8(mean + deviation * v2 * scale));
        }
    }
    Ok(rows)
}

type TextTable = (Vec<TypeId>, Vec<Vec<Option<String>>>);

/// The column types of a query and its rows as text (`SPI_getvalue`).
fn source(cx: &mut ExecContext, sql: &str) -> Result<TextTable> {
    // An error position is one in this text, not in the statement that called.
    let mut cursor = spi::open_query(cx, sql).map_err(|mut e| {
        if let Some(position) = e.position.take() {
            e.internal_position = Some(position);
            e.internal_query = Some(sql.to_string());
        }
        e
    })?;
    let types = cursor.column_types();
    let rows = cursor.fetch(cx, None)?;
    let io = cx.se.io_ctx();
    let rows = rows
        .iter()
        .map(|row| row.iter().zip(&types).map(|(d, ty)| pgarbor_types::io::output_opt(&io, *ty, d)).collect())
        .collect::<Result<_>>()?;
    Ok((types, rows))
}

/// `BuildTupleFromCStrings`.
fn tuple(cx: &ExecContext, columns: &Columns, values: &[Option<String>]) -> Result<Datum> {
    let io = cx.se.io_ctx();
    let fields = columns
        .iter()
        .enumerate()
        .map(|(i, (_, ty))| match values.get(i).and_then(Option::as_deref) {
            Some(value) => pgarbor_types::io::input(&io, *ty, value),
            None => Ok(Datum::Null),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Datum::record(fields))
}

fn mismatch(message: &str, detail: String) -> PgError {
    PgError::new(SqlState::DATATYPE_MISMATCH, message).with_detail(detail)
}

fn source_error(detail: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid crosstab source data query").with_detail(detail)
}

/// Whether a source column of type `have` can fill a result column of type `wanted`.
fn compatible(have: TypeId, wanted: TypeId) -> bool {
    have.oid == wanted.oid && (wanted.typmod < 0 || wanted.typmod == have.typmod)
}

fn type_name(cx: &ExecContext, ty: TypeId) -> String {
    pgarbor_types::names::format_type(&cx.se.env, ty.oid, ty.typmod).unwrap_or_else(|_| ty.oid.to_string())
}

fn no_record() -> PgError {
    PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        "function returning record called in context that cannot accept type record",
    )
}

fn no_description() -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "materialize mode required, but it is not allowed in this context")
}

/// `crosstab(sql)`: consecutive rows of a row name fill its columns from the left.
fn crosstab(cx: &mut ExecContext, sql: &str, ret_oid: Oid, columns: Option<Columns>) -> Result<Vec<Datum>> {
    let (types, rows) = source(cx, sql)?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let &[name_type, _, value_type] = types.as_slice() else {
        return Err(source_error("The query must return 3 columns: row_name, category, and value."));
    };
    // PG `crosstab` (`tablefunc.c`): `TYPEFUNC_RECORD` -> 0A000, non-composite -> 42804.
    let columns = columns.ok_or_else(|| {
        if ret_oid == oids::RECORD {
            no_record()
        } else {
            PgError::new(SqlState::DATATYPE_MISMATCH, "return type must be a row type")
        }
    })?;
    const INVALID: &str = "invalid crosstab return type";
    let [(_, first), values @ ..] = columns.as_slice() else {
        return Err(mismatch(INVALID, "Return row must have at least two columns.".into()));
    };
    if values.is_empty() {
        return Err(mismatch(INVALID, "Return row must have at least two columns.".into()));
    }
    if !compatible(name_type, *first) {
        let detail = format!(
            "Source row_name datatype {} does not match return row_name datatype {}.",
            type_name(cx, name_type),
            type_name(cx, *first)
        );
        return Err(mismatch(INVALID, detail));
    }
    for (i, (_, wanted)) in values.iter().enumerate() {
        if !compatible(value_type, *wanted) {
            let detail = format!(
                "Source value datatype {} does not match return value datatype {} in column {}.",
                type_name(cx, value_type),
                type_name(cx, *wanted),
                i + 2
            );
            return Err(mismatch(INVALID, detail));
        }
    }
    let width = values.len();
    let mut out = Vec::new();
    let mut last: Option<Option<String>> = None;
    let mut at = 0;
    while at < rows.len() {
        cx.check_interrupts()?;
        let mut row = vec![None; width + 1];
        let mut skip = false;
        for i in 0..width {
            let Some(source) = rows.get(at) else { break };
            let name = &source[0];
            if i == 0 {
                row[0] = name.clone();
                if last.as_ref() == Some(name) {
                    skip = true;
                    break;
                }
            }
            if *name == row[0] {
                row[1 + i] = source[2].clone();
                if i + 1 < width {
                    at += 1;
                }
            } else {
                // The next row name has begun: its first row is read again.
                at -= 1;
                break;
            }
        }
        if !skip {
            out.push(tuple(cx, &columns, &row)?);
        }
        last = Some(row.swap_remove(0));
        at += 1;
    }
    Ok(out)
}

/// `crosstab(sql, categories)`: a column for each category, whatever rows a row name has.
fn crosstab_by_categories(cx: &mut ExecContext, sql: &str, categories: &str, columns: Option<Columns>) -> Result<Vec<Datum>> {
    let columns = columns.ok_or_else(no_description)?;
    if columns.len() < 2 {
        return Err(mismatch("invalid crosstab return type", "Return row must have at least two columns.".into()));
    }
    // A category name is a key of 63 bytes.
    fn key(name: &str) -> &[u8] {
        &name.as_bytes()[..name.len().min(63)]
    }
    let (types, rows) = source(cx, categories)?;
    let mut places: HashMap<Vec<u8>, usize> = HashMap::new();
    if !rows.is_empty() {
        if types.len() != 1 {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid crosstab categories query")
                .with_detail("The query must return one column."));
        }
        for (i, row) in rows.iter().enumerate() {
            let Some(name) = row[0].as_deref() else {
                return Err(PgError::new(SqlState(*b"22004"), "crosstab category value must not be null"));
            };
            if places.insert(key(name).to_vec(), i).is_some() {
                return Err(PgError::new(SqlState::DUPLICATE_OBJECT, "duplicate category name"));
            }
        }
    }
    let (types, rows) = source(cx, sql)?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    if places.is_empty() {
        return Err(PgError::new(SqlState(*b"21000"), "crosstab categories query must return at least one row"));
    }
    let width = types.len();
    if width < 3 {
        return Err(source_error("The query must return at least 3 columns: row_name, category, and value."));
    }
    let wanted = width - 2 + places.len();
    if columns.len() != wanted {
        let detail = format!("Return row must have {wanted} columns, not {}.", columns.len());
        return Err(mismatch("invalid crosstab return type", detail));
    }
    let mut out = Vec::new();
    let mut current: Vec<Option<String>> = Vec::new();
    let mut last: Option<Option<String>> = None;
    for row in &rows {
        cx.check_interrupts()?;
        let name = &row[0];
        if last.as_ref() != Some(name) {
            if last.is_some() {
                out.push(tuple(cx, &columns, &current)?);
            }
            current = vec![None; wanted];
            current[..width - 2].clone_from_slice(&row[..width - 2]);
        }
        if let Some(&place) = row[width - 2].as_deref().and_then(|c| places.get(key(c))) {
            current[place + width - 2] = row[width - 1].clone();
        }
        last = Some(name.clone());
    }
    out.push(tuple(cx, &columns, &current)?);
    Ok(out)
}

/// `quote_literal_cstr`.
fn quote_literal(value: &str) -> String {
    let quoted = value.replace('\'', "''");
    if quoted.contains('\\') {
        format!("E'{}'", quoted.replace('\\', "\\\\"))
    } else {
        format!("'{quoted}'")
    }
}

/// One node of the tree whose children are being listed.
struct Level {
    rows: std::vec::IntoIter<Vec<Option<String>>>,
    /// The length of the branch of the node.
    branch: usize,
}

/// `connectby(table, key, parent key, [order by,] start, max depth [, delimiter])`.
fn connectby(cx: &mut ExecContext, serial: bool, args: &[Datum], columns: Option<Columns>) -> Result<Vec<Datum>> {
    let columns = columns.ok_or_else(no_description)?;
    let (relation, key, parent) = (text(args, 0)?, text(args, 1)?, text(args, 2)?);
    let order = if serial { Some(text(args, 3)?) } else { None };
    let first = 3 + usize::from(serial);
    let start = text(args, first)?.to_string();
    let max_depth = int4(args, first + 1)?;
    let show_branch = args.len() == first + 3;
    let delimiter = if show_branch { text(args, first + 2)?.to_string() } else { "~".to_string() };

    const INVALID: &str = "invalid connectby return type";
    let wanted = 3 + usize::from(show_branch) + usize::from(serial);
    if columns.len() != wanted {
        let detail = format!("Return row must have {wanted} columns, not {}.", columns.len());
        return Err(mismatch(INVALID, detail));
    }
    let must = |i: usize, ty: Oid, place: &str, name: &str| {
        if columns.get(i).is_some_and(|c| c.1.oid == ty) {
            Ok(())
        } else {
            Err(mismatch(INVALID, format!("{place} return column ({name}) must be type {}.", type_name(cx, TypeId::of(ty)))))
        }
    };
    must(2, oids::INT4, "Third", "depth")?;
    if show_branch {
        must(3, oids::TEXT, "Fourth", "branch")?;
        if serial {
            must(4, oids::INT4, "Fifth", "serial")?;
        }
    } else if serial {
        must(3, oids::INT4, "Fourth", "serial")?;
    }

    let mut number = 1i64;
    let mut out = Vec::new();
    let mut emit = |cx: &ExecContext, key: Option<String>, parent: Option<String>, level: usize, branch: &str| {
        let mut row = vec![key, parent, Some(level.to_string())];
        if show_branch {
            row.push(Some(branch.to_string()));
        }
        if serial {
            row.push(Some(number.to_string()));
            number += 1;
        }
        out.push(tuple(cx, &columns, &row)?);
        Ok::<_, PgError>(())
    };
    let children = |cx: &mut ExecContext, of: &str| -> Result<std::vec::IntoIter<Vec<Option<String>>>> {
        let mut sql = format!(
            "SELECT {key}, {parent} FROM {relation} WHERE {parent} = {} AND {key} IS NOT NULL AND {key} <> {parent}",
            quote_literal(of)
        );
        if let Some(order) = order {
            sql.push_str(" ORDER BY ");
            sql.push_str(order);
        }
        let (types, rows) = source(cx, &sql)?;
        if rows.is_empty() {
            return Ok(Vec::new().into_iter());
        }
        if types.len() < 2 {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid connectby source data query")
                .with_detail("The query must return at least two columns."));
        }
        for (i, label) in [(0, "key"), (1, "parent key")] {
            if !compatible(types[i], columns[i].1) {
                let detail = format!(
                    "Source {label} type {} does not match return {label} type {}.",
                    type_name(cx, types[i]),
                    type_name(cx, columns[i].1)
                );
                return Err(mismatch(INVALID, detail));
            }
        }
        Ok(rows.into_iter())
    };

    emit(cx, Some(start.clone()), None, 0, &start)?;
    let mut branch = start.clone();
    let mut stack = vec![Level { rows: children(cx, &start)?, branch: branch.len() }];
    loop {
        cx.check_interrupts()?;
        let depth = stack.len();
        let Some(level) = stack.last_mut() else { break };
        let Some(mut row) = level.rows.next() else {
            stack.pop();
            continue;
        };
        branch.truncate(level.branch);
        let found = row.swap_remove(0);
        let found_parent = row.swap_remove(0);
        if let Some(found) = &found {
            let checked = format!("{delimiter}{branch}{delimiter}");
            if checked.contains(&format!("{delimiter}{found}{delimiter}")) {
                return Err(PgError::new(SqlState(*b"42P19"), "infinite recursion detected"));
            }
            branch.push_str(&delimiter);
            branch.push_str(found);
        }
        emit(cx, found.clone(), found_parent, depth, &branch)?;
        if let Some(found) = found
            && (max_depth <= 0 || depth < max_depth as usize) {
                stack.push(Level { rows: children(cx, &found)?, branch: branch.len() });
            }
    }
    Ok(out)
}
