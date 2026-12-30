//! `\crosstabview [colV [colH [colD [sortcolH]]]]` (lease CLI-09), following PostgreSQL 18.7
//! `src/bin/psql/crosstabview.c` and `command.c:999-1017`.
use std::collections::HashMap;

use pgarbor::{ColumnInfo, FormatCode, Session, StatementResult};

use crate::cmd::shell_meta::{self, ShellSettings};
use crate::cmd::shell_send;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::display;
use crate::sql_script::ScriptItem;
use crate::table::{self, Expanded, Format, Table};

const MAX_COLUMNS: usize = 1600;

#[derive(Clone, Debug, PartialEq, Eq)]
enum CtvArg {
    Index(i32),
    Name(String),
}

/// Executes `sql` quietly and renders its result pivoted by `[colV [colH [colD [sortcolH]]]]`.
pub(super) fn run(
    ctx: &mut Ctx,
    session: &mut Session,
    settings: &mut ShellSettings,
    item: &ScriptItem,
    sql: &str,
    arg: &str,
) -> CliResult<()> {
    let args = parse_args(arg);
    let Some(statements) = shell_send::run_quiet(ctx, session, settings, item, sql)? else {
        return Ok(());
    };
    let Some(StatementResult::Rows { columns, rows, .. }) = statements.last().map(|s| &s.result) else {
        shell_meta::write_diagnostic(ctx, "\\crosstabview: statement did not return a result set");
        return Ok(());
    };
    let (col_v, col_h, col_d, sort_col_h) = match resolve_specs(&args, columns) {
        Ok(cols) => cols,
        Err(msg) => { shell_meta::write_diagnostic(ctx, &msg); return Ok(()); }
    };

    let mut vert_keys: Vec<Option<String>> = Vec::new();
    let mut vert_map: HashMap<Option<String>, usize> = HashMap::new();
    let mut horiz_keys: Vec<Option<String>> = Vec::new();
    let mut horiz_sorts: Vec<Option<String>> = Vec::new();
    let mut horiz_map: HashMap<Option<String>, usize> = HashMap::new();
    let mut records: Vec<(usize, usize, Option<String>)> = Vec::with_capacity(rows.len());

    // Collect distinct V/H headers in first-seen order while decoding cells once.
    for row in rows {
        let h_val = encode_cell(session, &columns[col_h], &row[col_h])?;
        let s_val = match sort_col_h {
            Some(sc) => encode_cell(session, &columns[sc], &row[sc])?,
            None => None,
        };
        let h_idx = match horiz_map.get(&h_val) {
            Some(&idx) => idx,
            None => {
                let idx = horiz_keys.len();
                if idx >= MAX_COLUMNS {
                    shell_meta::write_diagnostic(ctx, &format!("\\crosstabview: maximum number of columns ({MAX_COLUMNS}) exceeded"));
                    return Ok(());
                }
                horiz_map.insert(h_val.clone(), idx);
                horiz_keys.push(h_val);
                horiz_sorts.push(s_val);
                idx
            }
        };
        let v_val = encode_cell(session, &columns[col_v], &row[col_v])?;
        let v_idx = match vert_map.get(&v_val) {
            Some(&idx) => idx,
            None => {
                let idx = vert_keys.len();
                vert_map.insert(v_val.clone(), idx);
                vert_keys.push(v_val);
                idx
            }
        };
        records.push((v_idx, h_idx, encode_cell(session, &columns[col_d], &row[col_d])?));
    }

    let num_cols = horiz_keys.len();
    let mut order: Vec<usize> = (0..num_cols).collect();
    if sort_col_h.is_some() {
        order.sort_by_key(|&i| parse_rank(horiz_sorts[i].as_deref()));
    }
    let mut horiz_rank = vec![0usize; num_cols];
    for (rank, &orig) in order.iter().enumerate() {
        horiz_rank[orig] = rank;
    }

    let null_display = settings.display.style.null.as_str();
    let null_err = if null_display.is_empty() { "(null)" } else { null_display };
    let mut headers = Vec::with_capacity(num_cols + 1);
    headers.push(columns[col_v].name.clone());
    headers.extend(order.iter().map(|&i| horiz_keys[i].clone().unwrap_or_else(|| null_display.to_string())));

    let mut right_align = Vec::with_capacity(num_cols + 1);
    right_align.push(table::is_numeric_oid(columns[col_v].type_oid));
    right_align.extend(std::iter::repeat_n(table::is_numeric_oid(columns[col_d].type_oid), num_cols));

    let mut grid: Vec<Vec<Option<String>>> = vert_keys
        .iter()
        .map(|vk| {
            let mut r = Vec::with_capacity(num_cols + 1);
            r.push(Some(vk.clone().unwrap_or_else(|| null_display.to_string())));
            r.resize(num_cols + 1, None);
            r
        })
        .collect();

    for (v_idx, h_idx, d_val) in records {
        let c = 1 + horiz_rank[h_idx];
        if grid[v_idx][c].is_some() {
            let r_label = vert_keys[v_idx].as_deref().unwrap_or(null_err);
            let c_label = horiz_keys[h_idx].as_deref().unwrap_or(null_err);
            shell_meta::write_diagnostic(
                ctx,
                &format!("\\crosstabview: query result contains multiple data values for row \"{r_label}\", column \"{c_label}\""),
            );
            return Ok(());
        }
        grid[v_idx][c] = Some(d_val.unwrap_or_else(|| null_display.to_string()));
    }
    for row in &mut grid {
        for cell in row.iter_mut().skip(1) {
            if cell.is_none() { *cell = Some(String::new()); }
        }
    }

    let table = Table { headers, rows: grid, right_align };
    let style = &settings.display.style;
    let text = if style.format == Format::Csv {
        table::render_psql_csv(&table, style)
    } else {
        let width = if style.expanded == Expanded::Auto || style.format == Format::Wrapped {
            display::width_for(&settings.display)
        } else {
            0
        };
        table::render(&table, style, width)?
    };
    display::emit_text(ctx, &text, settings.display.pager);
    Ok(())
}

fn resolve_specs(args: &[CtvArg], columns: &[ColumnInfo]) -> Result<(usize, usize, usize, Option<usize>), String> {
    if columns.len() < 3 {
        return Err("\\crosstabview: query must return at least three columns".to_string());
    }
    let col_v = args.first().map_or(Ok(0), |s| resolve_column(s, columns))?;
    let col_h = args.get(1).map_or(Ok(1), |s| resolve_column(s, columns))?;
    if col_v == col_h {
        return Err("\\crosstabview: vertical and horizontal headers must be different columns".to_string());
    }
    let col_d = match args.get(2) {
        None if columns.len() != 3 => {
            return Err("\\crosstabview: data column must be specified when query returns more than three columns".to_string());
        }
        None => (0..columns.len()).find(|&i| i != col_v && i != col_h).unwrap_or(2),
        Some(spec) => resolve_column(spec, columns)?,
    };
    let sort_col_h = match args.get(3) {
        None => None,
        Some(spec) => Some(resolve_column(spec, columns)?),
    };
    Ok((col_v, col_h, col_d, sort_col_h))
}

fn encode_cell(session: &Session, col: &ColumnInfo, datum: &pgarbor::Datum) -> CliResult<Option<String>> {
    let encoded = session.encode_value(col.value_type(), datum, FormatCode::Text).map_err(CliError::from)?;
    Ok(encoded.map(|b| String::from_utf8_lossy(&b).into_owned()))
}

/// Parses up to 4 whitespace-separated arguments matching `psql_scan_slash_option(OT_NORMAL)`
/// plus `dequote_downcase_identifier`: unquoted all-digit tokens are column numbers; quoted
/// tokens (including `"1"`) are column names with quoted case preserved.
fn parse_args(input: &str) -> Vec<CtvArg> {
    let mut args = Vec::new();
    let mut chars = input.chars().peekable();
    while args.len() < 4 {
        while chars.peek().is_some_and(|c| c.is_whitespace()) { chars.next(); }
        if chars.peek().is_none() { break; }
        let mut raw = String::new();
        let mut had_quote = false;
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() { break; }
            match c {
                '"' => {
                    had_quote = true;
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '"' {
                            if chars.peek() == Some(&'"') { chars.next(); raw.push('"'); } else { break; }
                        } else {
                            raw.push(ch);
                        }
                    }
                }
                '\'' => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\'' {
                            if chars.peek() == Some(&'\'') { chars.next(); raw.push('\''); } else { break; }
                        } else {
                            raw.push(ch);
                        }
                    }
                }
                '\\' => break,
                other => { chars.next(); raw.push(other.to_ascii_lowercase()); }
            }
        }
        if !had_quote && !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
            args.push(CtvArg::Index(raw.parse::<i32>().unwrap_or(0)));
        } else {
            args.push(CtvArg::Name(raw));
        }
    }
    args
}

fn resolve_column(spec: &CtvArg, columns: &[ColumnInfo]) -> Result<usize, String> {
    match spec {
        CtvArg::Index(n) => {
            let idx = *n - 1;
            if idx < 0 || idx as usize >= columns.len() {
                return Err(format!("\\crosstabview: column number {n} is out of range 1..{}", columns.len()));
            }
            Ok(idx as usize)
        }
        CtvArg::Name(name) => {
            let mut found = None;
            for (i, col) in columns.iter().enumerate() {
                if col.name == *name {
                    if found.is_some() {
                        return Err(format!("\\crosstabview: ambiguous column name: \"{name}\""));
                    }
                    found = Some(i);
                }
            }
            found.ok_or_else(|| format!("\\crosstabview: column name not found: \"{name}\""))
        }
    }
}

/// Parses an integer rank matching PG's `rankSort`: `/^-?\d+$/` via `atoi`, else `0`.
fn parse_rank(val: Option<&str>) -> i32 {
    let Some(s) = val else { return 0 };
    let digits = s.strip_prefix('-').unwrap_or(s);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<i32>().unwrap_or(0)
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::display::Display;
    use crate::sql_script::ItemKind;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }

    fn run_ctv(session: &mut Session, settings: &mut ShellSettings, sql: &str, cmd: &str) -> (String, String, bool) {
        let (out, err) = (Buf::default(), Buf::default());
        let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
        let item = ScriptItem { kind: ItemKind::Sent { command: cmd.to_string() }, text: sql.to_string(), line: 1, index: 1 };
        shell_send::run_sent(&mut ctx, session, settings, "main", &item, cmd).expect("run_sent");
        (String::from_utf8_lossy(&out.0.lock().expect("lock")).into_owned(), String::from_utf8_lossy(&err.0.lock().expect("lock")).into_owned(), ctx.failed)
    }

    #[test]
    fn parses_args_preserving_quotes_and_limit() {
        assert_eq!(parse_args(""), vec![]);
        assert_eq!(parse_args("1 \"1\" Foo 'Bar' ignored"), vec![CtvArg::Index(1), CtvArg::Name("1".into()), CtvArg::Name("foo".into()), CtvArg::Name("Bar".into())]);
        assert_eq!(parse_args("\"a\"\"b\""), vec![CtvArg::Name("a\"b".into())]);
        assert_eq!((parse_rank(Some("-12")), parse_rank(Some("42")), parse_rank(Some("abc")), parse_rank(Some("-")), parse_rank(None)), (-12, 42, 0, 0, 0));
    }

    #[test]
    fn crosstabview_pivots_sorts_and_validates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = pgarbor::Database::create(dir.path().join("ctv.pga"), pgarbor::OpenOptions::default()).expect("db");
        let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        let mut settings = ShellSettings { display: Display::plain(), ..ShellSettings::default() };

        // Default 3-column pivot preserving first-seen order and empty missing cells.
        let (out, err, failed) = run_ctv(&mut s, &mut settings, "VALUES ('r1','c2',10),('r1','c1',20),('r2','c1',30)", "\\crosstabview");
        assert!(!failed && err.is_empty(), "stderr: {err}");
        assert_eq!(out, " column1 | c2 | c1 \n---------+----+----\n r1      | 10 | 20\n r2      |    | 30\n(2 rows)\n\n");

        // Explicit column indices and names.
        let (out, err, failed) = run_ctv(&mut s, &mut settings, "SELECT v, h, d FROM (VALUES ('a','x',1),('b','y',2)) t(v,h,d)", "\\crosstabview h V 3");
        assert!(!failed && err.is_empty(), "stderr: {err}");
        assert!(out.contains(" h | a | b "), "out: {out}");

        // Quoted "1" is matched as a column name, not column index 1.
        let (out, err, failed) = run_ctv(&mut s, &mut settings, "SELECT 1 AS a, 2 AS b, 3 AS \"1\"", "\\crosstabview \"1\" a b");
        assert!(!failed && err.is_empty(), "stderr: {err}");
        assert!(out.contains(" 1 | 1 "), "out: {out}");

        // 4th sortcolH integer ranking (negative, positive, non-integer -> 0) stably.
        let sort_sql = "SELECT v, h, d, rk FROM (VALUES ('r','c10','a','10'),('r','cneg','b','-5'),('r','cbad','c','x'),('r','c0','d','0')) t(v,h,d,rk)";
        let (out, err, failed) = run_ctv(&mut s, &mut settings, sort_sql, "\\crosstabview v h d rk");
        assert!(!failed && err.is_empty(), "stderr: {err}");
        assert!(out.contains(" v | cneg | cbad | c0 | c10 "), "sorted out: {out}");

        // NULL headers and NULL values with custom null display.
        settings.display.style.null = "NULL".into();
        let (out, err, failed) = run_ctv(&mut s, &mut settings, "VALUES (NULL::text,'h1',NULL::int),('r1',NULL::text,5)", "\\crosstabview");
        assert!(!failed && err.is_empty(), "stderr: {err}");
        assert!(out.contains("h1") && out.contains("NULL") && out.contains("5"), "null out: {out}");
        settings.display.style.null.clear();

        // Empty 0-row result.
        let (out, err, failed) = run_ctv(&mut s, &mut settings, "SELECT 1 AS v, 2 AS h, 3 AS d WHERE false", "\\crosstabview");
        assert!(!failed && err.is_empty(), "stderr: {err}");
        assert_eq!(out, " v \n---\n(0 rows)\n\n");

        // Error diagnostics matching PG 18.7 verbatim.
        for (sql, cmd, expected) in [
            ("SELECT 1, 2", "\\crosstabview", "\\crosstabview: query must return at least three columns"),
            ("SELECT 1, 2, 3", "\\crosstabview 1 1", "\\crosstabview: vertical and horizontal headers must be different columns"),
            ("SELECT 1, 2, 3, 4", "\\crosstabview 1 2", "\\crosstabview: data column must be specified when query returns more than three columns"),
            ("SELECT 1, 2, 3", "\\crosstabview 9", "\\crosstabview: column number 9 is out of range 1..3"),
            ("SELECT 1 AS a, 2 AS a, 3 AS b", "\\crosstabview a", "\\crosstabview: ambiguous column name: \"a\""),
            ("SELECT 1 AS a, 2 AS b, 3 AS c", "\\crosstabview nope", "\\crosstabview: column name not found: \"nope\""),
            ("VALUES ('r','c',1),('r','c',2)", "\\crosstabview", "\\crosstabview: query result contains multiple data values for row \"r\", column \"c\""),
            ("VALUES (NULL::text,NULL::text,1),(NULL::text,NULL::text,2)", "\\crosstabview", "\\crosstabview: query result contains multiple data values for row \"(null)\", column \"(null)\""),
        ] {
            let (_, err, failed) = run_ctv(&mut s, &mut settings, sql, cmd);
            assert!(failed && err.trim() == expected, "{cmd}: got {err:?}, expected {expected:?}");
        }

        s.close();
        db.close().expect("close");
    }
}
