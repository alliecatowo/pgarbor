//! psql-style result tables (lease CLI-01). Pure string rendering, no I/O.
//!
//! ## Aligned format (`psql` default, `\pset format aligned`, border 1)
//! ```text
//!  id | name  |  price
//! ----+-------+--------
//!   1 | apple |   1.50
//!  22 | pear  |
//! (2 rows)
//! ```
//! * Column width = max display width (terminal columns, see [`display_width`]) of header and cells.
//!   Header cells are CENTERED (extra space goes to the right); data cells are LEFT aligned except
//!   numeric columns (`right_align[i] == true`) which are RIGHT aligned. Cells are separated by ` | `;
//!   each line starts with one space and the last cell is not padded when left-aligned (no trailing
//!   spaces).
//! * The rule line is `-` repeated `width + 2` per column joined by `+`.
//! * NULL is rendered by the caller as the empty string (psql default).
//! * Footer `(N rows)` / `(1 row)` / `(0 rows)`; omitted when `footer == false`.
//! * Values containing `\n` are printed raw (psql's `+` continuation markers are a documented gap).
//! * A result with zero columns prints only the footer-less empty string.
//!
//! ## Display options ([`Style`], `\pset`, `\t`, `\a`, `\x`)
//! [`Style::default`] is the plain output above. Other options (checked against psql 18 `print.c`):
//! * `border` 0: no leading space, no `|`; cells separated by one space; the rule is `-` per column
//!   joined by a space. `border` 2: a rule above the header and below the rows, every line framed by
//!   `| ` and ` |`, every cell padded to its width.
//! * `null`: the text shown for NULL in aligned, unaligned and expanded output.
//! * `tuples_only` (`\t`): no header and rule, no top rule for border 2, no footer.
//! * `unaligned` (`\a`): fields joined by `field_sep` (default `|`), no padding, no rule. The footer
//!   follows the rows directly.
//! * `expanded` ([`Expanded`]): `On` always uses [`render_expanded_with`]; `Auto` uses it when the
//!   aligned table is wider than the terminal width passed to [`render`] (0 = unknown, never expands).
//!
//! ## CSV (`render_csv`)
//! RFC 4180: fields containing `,` `"` `\n` `\r` are quoted with `"` doubled; header row first; rows
//! end with `\n`; NULL (`None`) is an empty unquoted field, empty string is `""`.
//!
//! ## Expanded (`render_expanded`, psql `\x`)
//! ```text
//! -[ RECORD 1 ]-----
//! id   | 1
//! name | apple
//! ```
//! Header line `-[ RECORD n ]` padded with `-` to (name width + 3 + value width max), names left
//! aligned padded to the longest name.
use crate::ctx::CliError;

/// A table to print.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Table {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// Per column: right-align (numeric types).
    pub right_align: Vec<bool>,
}

/// `\x` mode (psql `expanded`): off, on, or `auto` (expand only when too wide for the terminal).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Expanded {
    #[default]
    Off,
    On,
    Auto,
}

/// Display options of the terminal output (module docs). `Style::default()` is the plain output.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Style {
    /// `\pset border`: 0, 1 (default) or 2.
    pub border: u8,
    /// `\pset null`: text shown for NULL (empty by default).
    pub null: String,
    /// `\pset footer`: print the `(N rows)` footer.
    pub footer: bool,
    /// `\t` / `\pset tuples_only`: rows only.
    pub tuples_only: bool,
    /// `\a` / `\pset format unaligned`.
    pub unaligned: bool,
    /// `\pset fieldsep`: separator of unaligned fields.
    pub field_sep: String,
    /// `\pset format wrapped`: cells are wrapped to fit the terminal width (border 1 only).
    pub wrapped: bool,
    /// `\x`.
    pub expanded: Expanded,
    /// `\pset format csv` typed in the shell: CSV is printed by psql's rules ([`render_psql_csv`]),
    /// not by those of `--format csv` ([`render_csv`]).
    pub psql_csv: bool,
}

impl Default for Style {
    fn default() -> Style {
        Style {
            border: 1,
            null: String::new(),
            footer: true,
            tuples_only: false,
            unaligned: false,
            field_sep: "|".to_string(),
            wrapped: false,
            expanded: Expanded::Off,
            psql_csv: false,
        }
    }
}

/// Terminal columns a text occupies: East Asian wide characters count 2, combining marks 0.
pub fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

/// Render a table with the display options of `style` (module docs). `columns` is the terminal
/// width used by `\x auto`; 0 means unknown (output is never expanded then).
pub fn render(t: &Table, style: &Style, columns: usize) -> Result<String, CliError> {
    let wrapped = style.wrapped && !style.unaligned;
    let widths = if wrapped { wrapped_widths(t, style, columns) } else { column_widths(t, style) };
    let header_widths: Vec<usize> = t.headers.iter().map(|h| cell_width(h)).collect();
    let expand = match style.expanded {
        Expanded::Off => false,
        Expanded::On => true,
        Expanded::Auto => {
            columns > 0
                && t.headers.len() > 1
                && (columns < total_width(&header_widths, style.border) || columns < total_width(&widths, style.border))
        }
    };
    if expand {
        if style.unaligned {
            Ok(render_unaligned_expanded(t, style))
        } else {
            Ok(ended(render_expanded_lines(t, style)))
        }
    } else if style.unaligned {
        render_unaligned(t, style)
    } else {
        Ok(ended(render_aligned_lines(t, style, &widths, wrapped)))
    }
}

/// Width of an aligned table with `widths` (psql's `width_total`): the cells plus the separators.
fn total_width(widths: &[usize], border: u8) -> usize {
    let count = widths.len();
    let separators = match border {
        0 => count,
        1 => (3 * count).saturating_sub(1),
        _ => 3 * count + 1,
    };
    separators + widths.iter().sum::<usize>()
}

/// Column widths of the wrapped format (psql `print_aligned_text`): when the table is wider than
/// `columns`, the columns with the highest max/average ratio shrink one character at a time, but no
/// column goes below its header. Without a width (`columns == 0`) nothing shrinks.
fn wrapped_widths(t: &Table, style: &Style, columns: usize) -> Vec<usize> {
    let max_widths = column_widths(t, style);
    let header_widths: Vec<usize> = t.headers.iter().map(|h| cell_width(h)).collect();
    let mut widths = max_widths.clone();
    if columns == 0 || columns < total_width(&header_widths, style.border) {
        return widths;
    }
    let rows = t.rows.len();
    let average: Vec<usize> = (0..t.headers.len())
        .map(|i| {
            let sum: usize = t.rows.iter().map(|row| cell_width(cell(row, i, style))).sum();
            if rows == 0 { 0 } else { sum / rows }
        })
        .collect();
    let mut total = total_width(&widths, style.border);
    while total > columns {
        let mut worst = None;
        let mut max_ratio = 0.0_f64;
        for i in 0..widths.len() {
            if average[i] > 0 && widths[i] > header_widths[i] {
                let ratio = widths[i] as f64 / average[i] as f64 + max_widths[i] as f64 * 0.01;
                if ratio > max_ratio {
                    max_ratio = ratio;
                    worst = Some(i);
                }
            }
        }
        let Some(i) = worst else { break };
        widths[i] -= 1;
        total -= 1;
    }
    widths
}

/// Where a wrapped piece of a cell starts: the cell itself, a new line of a newline, or the rest of a wrap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
    First,
    Newline,
    Wrap,
}

/// The lines of a cell as psql shows them (`pg_wcsformat`): a newline starts a new line, a tab
/// advances to the next multiple of eight, `\r` and other control characters are escaped.
fn cell_lines(value: &str) -> Vec<String> {
    value
        .split('\n')
        .map(|line| {
            let mut shown = String::with_capacity(line.len());
            // The display width of `shown`, kept as it grows, so that a tab costs its own spaces only.
            let mut width = 0;
            for c in line.chars() {
                if c == '\t' {
                    let fill = 8 - width % 8;
                    shown.extend(std::iter::repeat_n(' ', fill));
                    width += fill;
                    continue;
                }
                let piece = match c {
                    '\r' => "\\r".to_owned(),
                    c if c.is_ascii_control() => format!("\\x{:02X}", u32::from(c)),
                    c if c.is_control() => format!("\\u{:04X}", u32::from(c)),
                    c => c.to_string(),
                };
                width += display_width(&piece);
                shown.push_str(&piece);
            }
            shown
        })
        .collect()
}

/// The terminal columns of the widest line of a cell.
fn cell_width(value: &str) -> usize {
    cell_lines(value).iter().map(|line| display_width(line)).max().unwrap_or(0)
}

/// Lines each ended by a newline, then the empty line psql prints after a table.
fn ended(mut lines: Vec<String>) -> String {
    lines.push(String::new());
    lines.push(String::new());
    lines.join("\n")
}

/// Split a cell into the pieces printed on successive lines: newlines first, then `width` columns
/// per line (psql `strlen_max_width`; one character is always taken so the loop advances).
fn wrap_cell(value: &str, width: usize) -> Vec<(String, Start)> {
    let mut pieces = Vec::new();
    for (k, line) in cell_lines(value).iter().enumerate() {
        let mut rest = line.as_str();
        let mut c = 0;
        loop {
            let (chunk, tail) = split_width(rest, width);
            let start = match (k, c) {
                (0, 0) => Start::First,
                (_, 0) => Start::Newline,
                _ => Start::Wrap,
            };
            pieces.push((chunk.to_string(), start));
            if tail.is_empty() {
                break;
            }
            rest = tail;
            c += 1;
        }
    }
    pieces
}

/// The longest prefix of `text` that fits `max` columns (at least one character), and the rest.
fn split_width(text: &str, max: usize) -> (&str, &str) {
    let mut used = 0;
    let mut end = 0;
    for (i, ch) in text.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if end > 0 && used + w > max {
            break;
        }
        used += w;
        end = i + ch.len_utf8();
    }
    text.split_at(end)
}

/// Per column: the widest of the header and every cell (NULL cells show `style.null`).
fn column_widths(t: &Table, style: &Style) -> Vec<usize> {
    let mut widths: Vec<usize> = t.headers.iter().map(|s| cell_width(s)).collect();
    for row in &t.rows {
        for (i, width) in widths.iter_mut().enumerate() {
            *width = (*width).max(cell_width(cell(row, i, style)));
        }
    }
    widths
}

/// The text of cell `i` of `row`; NULL and missing cells show `style.null`.
fn cell<'a>(row: &'a [Option<String>], i: usize, style: &'a Style) -> &'a str {
    row.get(i).and_then(Option::as_deref).unwrap_or(style.null.as_str())
}

/// The rule line under the header (and, for border 2, the frame lines).
fn rule_line(widths: &[usize], border: u8) -> String {
    if widths.is_empty() {
        return match border { 0 => "", 1 => "--", _ => "+--+" }.to_string();
    }
    match border {
        0 => widths.iter().map(|w| "-".repeat(*w)).collect::<Vec<_>>().join(" "),
        1 => widths.iter().map(|w| "-".repeat(w + 2)).collect::<Vec<_>>().join("+"),
        _ => format!("+{}+", widths.iter().map(|w| "-".repeat(w + 2)).collect::<Vec<_>>().join("+")),
    }
}

/// Aligned and wrapped output (psql `print_aligned_text`, ASCII lines). A cell of several lines ends
/// each but its last with `+`; a wrapped piece ends with `.` and the next one starts with `.`.
fn render_aligned_lines(t: &Table, style: &Style, widths: &[usize], wrapped: bool) -> Vec<String> {
    let count = t.headers.len();
    let border = style.border;
    let mut lines: Vec<String> = Vec::new();
    if !style.tuples_only {
        if border >= 2 {
            lines.push(rule_line(widths, border));
        }
        let headers: Vec<Vec<String>> = t.headers.iter().map(|h| cell_lines(h)).collect();
        // A table without columns has no header line.
        let height = headers.iter().map(Vec::len).max().unwrap_or(0);
        for line in 0..height {
            let mut out = String::new();
            if border >= 2 { out.push('|'); }
            for i in 0..count {
                if border != 0 { out.push(' '); }
                let text = headers[i].get(line).map_or("", String::as_str);
                let pad = widths[i].saturating_sub(display_width(text));
                out.push_str(&" ".repeat(pad / 2));
                out.push_str(text);
                out.push_str(&" ".repeat(pad - pad / 2));
                out.push(if line + 1 < headers[i].len() { '+' } else { ' ' });
                if border != 0 && i + 1 < count { out.push('|'); }
            }
            if border >= 2 { out.push('|'); }
            lines.push(out);
        }
        lines.push(rule_line(widths, border));
    }
    for row in if count == 0 { &[][..] } else { &t.rows[..] } {
        let pieces: Vec<Vec<(String, Start)>> = (0..count)
            .map(|i| wrap_cell(cell(row, i, style), if wrapped { widths[i] } else { usize::MAX }))
            .collect();
        let height = pieces.iter().map(Vec::len).max().unwrap_or(0);
        for line in 0..height {
            let mut out = String::new();
            if border >= 2 { out.push('|'); }
            for j in 0..count {
                let last = j + 1 == count;
                let current = pieces[j].get(line);
                let next = pieces[j].get(line + 1);
                if border != 0 {
                    out.push(if matches!(current, Some((_, Start::Wrap))) { '.' } else { ' ' });
                }
                // The last column is padded only when a marker or the border follows it.
                let fill = !last || border >= 2;
                match current {
                    Some((text, _)) => {
                        let pad = widths[j].saturating_sub(display_width(text));
                        if t.right_align.get(j).copied().unwrap_or(false) {
                            out.push_str(&" ".repeat(pad));
                            out.push_str(text);
                        } else {
                            out.push_str(text);
                            if fill || next.is_some() { out.push_str(&" ".repeat(pad)); }
                        }
                    }
                    None if fill => out.push_str(&" ".repeat(widths[j])),
                    None => {}
                }
                match next {
                    Some((_, Start::Wrap)) => out.push('.'),
                    Some((_, _)) => out.push('+'),
                    None if fill => out.push(' '),
                    None => {}
                }
                if border != 0 && !last { out.push('|'); }
            }
            if border >= 2 { out.push('|'); }
            lines.push(out);
        }
    }
    if border >= 2 {
        lines.push(rule_line(widths, border));
    }
    if style.footer && !style.tuples_only {
        lines.push(footer_text(t.rows.len()));
    }
    lines
}

fn footer_text(rows: usize) -> String {
    format!("({rows} row{})", if rows == 1 { "" } else { "s" })
}

/// Unaligned output: `\a` (module docs). Fields are joined by `style.field_sep`.
fn render_unaligned(t: &Table, style: &Style) -> Result<String, CliError> {
    if t.headers.is_empty() {
        return Ok(String::new());
    }
    let count = t.headers.len();
    let mut lines: Vec<String> = Vec::new();
    if !style.tuples_only {
        lines.push(t.headers.join(&style.field_sep));
    }
    for row in &t.rows {
        let fields: Vec<&str> = (0..count).map(|i| cell(row, i, style)).collect();
        lines.push(fields.join(&style.field_sep));
    }
    if style.footer && !style.tuples_only {
        lines.push(footer_text(t.rows.len()));
    }
    Ok(lines.join("\n"))
}

/// Aligned output without the empty line after the table, for the tool's own listings.
pub fn render_aligned(t: &Table, footer: bool) -> Result<String, CliError> {
    let style = Style { footer, ..Style::default() };
    Ok(render_aligned_lines(t, &style, &column_widths(t, &style), false).join("\n"))
}

/// CSV output (module docs).
pub fn render_csv(t: &Table) -> Result<String, CliError> {
    let mut out = String::new();
    write_csv_record(&mut out, t.headers.iter().map(|s| Some(s.as_str())));
    for row in &t.rows {
        write_csv_record(&mut out, (0..t.headers.len()).map(|i| row.get(i).and_then(Option::as_deref)));
    }
    Ok(out)
}

/// psql's CSV (`print.c`, `print_csv_text` and `print_csv_vertical`): NULL prints the `\pset null`
/// text, an empty string is not quoted, `\t` drops the header, and `\x` prints `name,value` lines.
pub fn render_psql_csv(t: &Table, style: &Style) -> String {
    let mut out = String::new();
    let cell = |row: &Vec<Option<String>>, i: usize| row.get(i).and_then(Option::as_ref).unwrap_or(&style.null).clone();
    let mut record = |fields: &[&str]| {
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if field.contains([',', '"', '\n', '\r']) || *field == "\\." {
                out.push('"');
                out.push_str(&field.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(field);
            }
        }
        out.push('\n');
    };
    if style.expanded == Expanded::On {
        for row in &t.rows {
            for (i, header) in t.headers.iter().enumerate() {
                record(&[header, &cell(row, i)]);
            }
        }
    } else {
        if !style.tuples_only {
            record(&t.headers.iter().map(String::as_str).collect::<Vec<_>>());
        }
        for row in &t.rows {
            let cells: Vec<String> = (0..t.headers.len()).map(|i| cell(row, i)).collect();
            record(&cells.iter().map(String::as_str).collect::<Vec<_>>());
        }
    }
    out
}

/// Expanded output (module docs).
pub fn render_expanded(t: &Table) -> Result<String, CliError> {
    render_expanded_with(t, &Style::default())
}

/// Expanded output with the options of `style`, without the empty line after the last record.
pub fn render_expanded_with(t: &Table, style: &Style) -> Result<String, CliError> {
    Ok(render_expanded_lines(t, style).join("\n"))
}

/// Unaligned expanded output: `name|value` lines, records separated by an empty line.
fn render_unaligned_expanded(t: &Table, style: &Style) -> String {
    if t.rows.is_empty() || t.headers.is_empty() {
        return String::new();
    }
    let record = |row: &Vec<Option<String>>| {
        let fields: Vec<String> = t.headers.iter().enumerate()
            .map(|(i, name)| format!("{name}{}{}", style.field_sep, cell(row, i, style)))
            .collect();
        fields.join("\n")
    };
    t.rows.iter().map(record).collect::<Vec<_>>().join("\n\n")
}

/// Expanded output (psql `print_aligned_vertical`, ASCII lines).
fn render_expanded_lines(t: &Table, style: &Style) -> Vec<String> {
    if t.rows.is_empty() || t.headers.is_empty() {
        let footer = style.footer && !style.tuples_only;
        return if footer { vec![footer_text(t.rows.len())] } else { Vec::new() };
    }
    let border = style.border.min(2);
    let names: Vec<Vec<String>> = t.headers.iter().map(|h| cell_lines(h)).collect();
    let name_width = t.headers.iter().map(|h| cell_width(h)).max().unwrap_or(0);
    let names_multiline = names.iter().any(|n| n.len() > 1);
    let mut value_width = 0;
    let mut values_multiline = false;
    for row in &t.rows {
        for i in 0..t.headers.len() {
            let value = cell(row, i, style);
            value_width = value_width.max(cell_width(value));
            values_multiline |= value.contains('\n');
        }
    }
    // The record line of the last record must fit, so it sets the least width of the values.
    let separators = match border { 0 => 1 + usize::from(values_multiline), 1 => 3, _ => 7 };
    if !style.tuples_only {
        let digits = t.rows.len().to_string().len();
        let least = digits + match border { 0 => 9, 1 => 12, _ => 15 };
        value_width += least.saturating_sub(name_width + value_width + separators);
    }
    // With border 0 the record line has no room for the separator.
    let total = name_width + value_width + if border == 0 { 0 } else { separators };
    let rule = |record: Option<usize>| {
        let fill = if border == 0 { ' ' } else { '-' };
        let mut line = match (record, border) {
            (None, _) => String::new(),
            (Some(n), 0) => format!("* Record {n}"),
            (Some(n), 1) => format!("-[ RECORD {n} ]"),
            (Some(n), _) => format!("+-[ RECORD {n} ]"),
        };
        for at in line.len()..total {
            let joint = match border {
                1 => at == name_width + 1,
                2 => at == 0 || at == name_width + 3 || at + 1 == total,
                _ => false,
            };
            line.push(if joint { '+' } else { fill });
        }
        line
    };
    let mut lines = Vec::new();
    for (row_index, row) in t.rows.iter().enumerate() {
        if !style.tuples_only {
            lines.push(rule(Some(row_index + 1)));
        } else if row_index > 0 || border == 2 {
            lines.push(rule(None));
        }
        for (i, name) in names.iter().enumerate() {
            let value = cell_lines(cell(row, i, style));
            for k in 0..name.len().max(value.len()) {
                let mut line = String::from(if border == 2 { "| " } else { "" });
                let text = name.get(k).map_or("", String::as_str);
                line.push_str(text);
                line.push_str(&" ".repeat(name_width.saturating_sub(display_width(text))));
                if border > 0 || names_multiline {
                    line.push(if k + 1 < name.len() { '+' } else { ' ' });
                }
                if border > 0 {
                    line.push('|');
                }
                if k < value.len() || border == 2 {
                    line.push(' ');
                }
                let text = value.get(k).map_or("", String::as_str);
                line.push_str(text);
                let more = k + 1 < value.len();
                if more || border == 2 {
                    line.push_str(&" ".repeat(value_width.saturating_sub(display_width(text))));
                }
                if more { line.push('+'); } else if border == 2 { line.push(' '); }
                if border == 2 { line.push('|'); }
                lines.push(line);
            }
        }
    }
    if border == 2 {
        lines.push(rule(None));
    }
    lines
}

fn write_csv_record<'a>(out: &mut String, fields: impl Iterator<Item = Option<&'a str>>) {
    for (i, field) in fields.enumerate() {
        if i > 0 { out.push(','); }
        match field {
            None => {},
            Some(value) => {
                let quote = value.is_empty() || value.contains(',') || value.contains('"') || value.contains('\n') || value.contains('\r');
                if quote { out.push('"'); }
                for ch in value.chars() {
                    if ch == '"' { out.push_str("\"\""); } else { out.push(ch); }
                }
                if quote { out.push('"'); }
            }
        }
    }
    out.push('\n');
}

/// True for PG numeric type OIDs that psql right-aligns: int2 21, int4 23, int8 20, oid 26, float4 700,
/// float8 701, numeric 1700, money 790.
pub fn is_numeric_oid(oid: u32) -> bool {
    matches!(oid, 20 | 21 | 23 | 26 | 700 | 701 | 790 | 1700)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Table {
        Table { headers: vec!["id".into(), "name".into(), "price".into()],
            rows: vec![vec![Some("1".into()), Some("apple".into()), Some("1.50".into())],
                       vec![Some("22".into()), Some("pear".into()), None]],
            right_align: vec![true, false, true] }
    }

    #[test]
    fn aligned_numeric_cells_and_nulls() {
        let t = Table {
            headers: vec!["n".into(), "v".into()],
            rows: vec![vec![Some("123".into()), None], vec![Some("4".into()), Some("x".into())]],
            right_align: vec![true, false],
        };
        assert_eq!(render_aligned(&t, false).expect("render"),
            "  n  | v \n-----+---\n 123 | \n   4 | x");
    }

    #[test]
    fn aligned_example_and_footer() {
        assert_eq!(render_aligned(&example(), true).expect("render"),
            " id | name  | price \n----+-------+-------\n  1 | apple |  1.50\n 22 | pear  |      \n(2 rows)");
    }

    #[test]
    fn aligned_zero_and_one_row_footers() {
        let mut t = Table { headers: vec!["x".into()], rows: vec![], right_align: vec![] };
        assert_eq!(render_aligned(&t, true).expect("render"), " x \n---\n(0 rows)");
        t.rows.push(vec![None]);
        assert_eq!(render_aligned(&t, true).expect("render"), " x \n---\n \n(1 row)");
    }

    #[test]
    fn border_zero_and_two_follow_psql_layout() {
        let mut style = Style { border: 0, ..Style::default() };
        assert_eq!(render(&example(), &style, 0).expect("render"),
            "id name  price \n-- ----- -----\n 1 apple  1.50\n22 pear       \n(2 rows)\n\n");
        style.border = 2;
        assert_eq!(render(&example(), &style, 0).expect("render"),
            "+----+-------+-------+\n| id | name  | price |\n+----+-------+-------+\n|  1 | apple |  1.50 |\n| 22 | pear  |       |\n+----+-------+-------+\n(2 rows)\n\n");
    }

    #[test]
    fn null_text_tuples_only_and_footer_options() {
        let null = Style { null: "~".into(), ..Style::default() };
        assert!(render(&example(), &null, 0).expect("render").contains(" 22 | pear  |     ~"));
        let rows_only = Style { tuples_only: true, ..Style::default() };
        assert_eq!(render(&example(), &rows_only, 0).expect("render"), "  1 | apple |  1.50\n 22 | pear  |      \n\n");
        let no_footer = Style { footer: false, ..Style::default() };
        assert!(!render(&example(), &no_footer, 0).expect("render").contains("rows"));
    }

    #[test]
    fn unaligned_joins_fields_and_keeps_footer() {
        let unaligned = Style { unaligned: true, ..Style::default() };
        assert_eq!(render(&example(), &unaligned, 0).expect("render"), "id|name|price\n1|apple|1.50\n22|pear|\n(2 rows)");
        let semi = Style { unaligned: true, field_sep: ";".into(), footer: false, ..Style::default() };
        assert_eq!(render(&example(), &semi, 0).expect("render"), "id;name;price\n1;apple;1.50\n22;pear;");
    }

    #[test]
    fn auto_expands_only_when_wider_than_the_terminal() {
        let auto = Style { expanded: Expanded::Auto, ..Style::default() };
        assert!(render(&example(), &auto, 0).expect("render").starts_with(" id"));
        assert!(render(&example(), &auto, 10).expect("render").starts_with("-[ RECORD 1 ]"));
        assert!(render(&example(), &auto, 200).expect("render").starts_with(" id"));
    }

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(display_width("東京"), 4);
        assert_eq!(display_width("e\u{301}"), 1);
        let t = Table { headers: vec!["city".into()], rows: vec![vec![Some("東京".into())]], right_align: vec![false] };
        assert_eq!(render_aligned(&t, false).expect("render"), " city \n------\n 東京");
    }

    #[test]
    fn wrapped_format_matches_psql_layout_at_the_given_width() {
        let t = Table { headers: vec!["id".into(), "text".into(), "y".into()],
            rows: vec![vec![Some("1".into()), Some("abcdefgh abcdefgh abcdefgh abcdefgh".into()), Some("x".into())],
                       vec![Some("22".into()), Some("short".into()), Some("a\\nb".into())]],
            right_align: vec![true, false, false] };
        let wrapped = Style { wrapped: true, ..Style::default() };
        assert_eq!(render(&t, &wrapped, 30).expect("render"),
            " id |        text        | y  \n----+--------------------+----\n  1 | abcdefgh abcdefgh .| x\n    |.abcdefgh abcdefgh  | \n 22 | short              | a\\.\n    |                    |.nb\n(2 rows)\n\n");
    }

    #[test]
    fn csv_quotes_special_fields_and_distinguishes_null_empty() {
        let t = Table { headers: vec!["a,b".into(), "q".into(), "n".into()],
            rows: vec![vec![Some("a\"b".into()), Some("line\nnext".into()), Some(String::new())], vec![None, None, None]],
            right_align: vec![] };
        assert_eq!(render_csv(&t).expect("render"), "\"a,b\",q,n\n\"a\"\"b\",\"line\nnext\",\"\"\n,,\n");
    }

    #[test]
    fn default_style_and_unknown_width_keep_the_plain_output() {
        let t = example();
        let plain = format!("{}\n\n", render_aligned(&t, true).expect("render"));
        assert_eq!(render(&t, &Style::default(), 0).expect("render"), plain);
        let auto = Style { expanded: Expanded::Auto, ..Style::default() };
        assert_eq!(render(&t, &auto, 0).expect("render"), plain);
        let wrapped_unknown_width = Style { wrapped: true, ..Style::default() };
        assert_eq!(render(&t, &wrapped_unknown_width, 0).expect("render").lines().count(), plain.lines().count());
    }

    #[test]
    fn csv_quotes_carriage_returns() {
        let t = Table {
            headers: vec!["value".into()],
            rows: vec![vec![Some("a\rb".into())]],
            right_align: vec![],
        };
        assert_eq!(render_csv(&t).expect("render"), "value\n\"a\rb\"\n");
    }

    #[test]
    fn expanded_two_records() {
        let t = Table { headers: vec!["id".into(), "name".into()],
            rows: vec![vec![Some("1".into()), Some("apple".into())], vec![Some("2".into()), Some("pear".into())]],
            right_align: vec![] };
        assert_eq!(render_expanded(&t).expect("render"), "-[ RECORD 1 ]\nid   | 1\nname | apple\n-[ RECORD 2 ]\nid   | 2\nname | pear");
    }
}

#[cfg(test)]
mod tab_tests {
    use super::cell_lines;

    #[test]
    fn a_tab_advances_to_the_next_multiple_of_eight_columns() {
        // PostgreSQL 18.6, psql: E'a\tb' is shown as "a", seven spaces, "b"; a tab at a stop takes eight.
        assert_eq!(cell_lines("a\tb"), vec!["a       b".to_owned()]);
        assert_eq!(cell_lines("\t"), vec![" ".repeat(8)]);
        assert_eq!(cell_lines("12345678\tx"), vec![format!("12345678{}x", " ".repeat(8))]);
        assert_eq!(cell_lines("\u{e9}\tx"), vec!["\u{e9}       x".to_owned()]);
    }

    #[test]
    fn a_cell_of_many_tabs_is_expanded_in_linear_time() {
        let shown = cell_lines(&"\t".repeat(50_000)).pop().unwrap();
        assert_eq!(shown.len(), 8 * 50_000);
    }
}
