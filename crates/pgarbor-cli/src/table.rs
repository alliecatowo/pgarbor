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

/// `\pset format` (psql `printFormat`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    #[default]
    Aligned,
    Unaligned,
    Wrapped,
    Csv,
    Html,
    Asciidoc,
    Latex,
    LatexLongtable,
    TroffMs,
}

/// `\pset linestyle` (psql `pg_asciiformat`, `pg_asciiformat_old`, `pg_utf8format`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineStyle {
    #[default]
    Ascii,
    OldAscii,
    Unicode,
}

/// `\pset unicode_*_linestyle`: single or double box-drawing lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UniRule {
    #[default]
    Single,
    Double,
}

/// `\pset xheader_width` (psql `PRINT_XHEADER_*`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum XHeaderWidth {
    #[default]
    Full,
    Column,
    Page,
    Exact(i32),
}

/// A field or record separator (psql `printTextSeparator`): text, or the zero byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Separator {
    pub text: String,
    pub zero: bool,
}

/// Display options of the terminal output (module docs). `Style::default()` is the plain output.
/// Field names follow psql's `printTableOpt`; `\pset` sets them (see `crate::pset`).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Style {
    /// `\pset format`.
    pub format: Format,
    /// `\pset border`: psql stores the integer as an `unsigned short`; aligned output draws border 2 for 2 and above.
    pub border: u16,
    /// `\pset linestyle`.
    pub line_style: LineStyle,
    /// `\pset unicode_border_linestyle`, `unicode_column_linestyle`, `unicode_header_linestyle`.
    pub unicode_border: UniRule,
    pub unicode_column: UniRule,
    pub unicode_header: UniRule,
    /// `\pset null`: text shown for NULL (empty by default).
    pub null: String,
    /// `\pset footer`: print the `(N rows)` footer.
    pub footer: bool,
    /// `\t` / `\pset tuples_only`: rows only.
    pub tuples_only: bool,
    /// `\pset fieldsep` / `fieldsep_zero`: separator of unaligned fields.
    pub field_sep: Separator,
    /// `\pset recordsep` / `recordsep_zero`: end of each unaligned record.
    pub record_sep: Separator,
    /// `\pset csv_fieldsep`: one byte.
    pub csv_field_sep: u8,
    /// `\pset numericlocale`.
    pub numeric_locale: bool,
    /// `\pset title` / `\pset C`.
    pub title: Option<String>,
    /// `\pset tableattr` / `\pset T`: attributes of the HTML table tag.
    pub table_attr: Option<String>,
    /// `\x`.
    pub expanded: Expanded,
    /// `\pset xheader_width`.
    pub xheader_width: XHeaderWidth,
    /// `\pset pager_min_lines`.
    pub pager_min_lines: i32,
}

impl Default for Style {
    fn default() -> Style {
        Style {
            format: Format::Aligned,
            border: 1,
            line_style: LineStyle::Ascii,
            unicode_border: UniRule::Single,
            unicode_column: UniRule::Single,
            unicode_header: UniRule::Single,
            null: String::new(),
            footer: true,
            tuples_only: false,
            field_sep: Separator { text: "|".to_string(), zero: false },
            record_sep: Separator { text: "\n".to_string(), zero: false },
            csv_field_sep: b',',
            numeric_locale: false,
            title: None,
            table_attr: None,
            expanded: Expanded::Off,
            xheader_width: XHeaderWidth::Full,
            pager_min_lines: 0,
        }
    }
}

/// Terminal columns a text occupies: East Asian wide characters count 2, combining marks 0.
pub fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

/// Render a table with the display options of `style` (module docs). `columns` is the terminal
/// width used by `\x auto` and wrapping; 0 means unknown (output is never wrapped or expanded then).
pub fn render(t: &Table, style: &Style, columns: usize) -> Result<String, CliError> {
    crate::printer::print_table(t, style, columns)
}

pub(crate) fn footer_text(rows: usize) -> String {
    if rows == 1 { "(1 row)".to_string() } else { format!("({rows} rows)") }
}

/// Aligned output without the empty line after the table, for the tool's own listings.
pub fn render_aligned(t: &Table, footer: bool) -> Result<String, CliError> {
    let style = Style { footer, ..Style::default() };
    let text = crate::printer::aligned(t, &style, 0);
    Ok(text.strip_suffix("\n\n").unwrap_or(&text).to_string())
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
    render_expanded_with(t, &Style { expanded: Expanded::On, ..Style::default() })
}

/// Expanded output with the options of `style` (psql `print_aligned_vertical`).
pub fn render_expanded_with(t: &Table, style: &Style) -> Result<String, CliError> {
    let style = Style { expanded: Expanded::On, ..style.clone() };
    let text = crate::printer::print_table(t, &style, 0)?;
    Ok(text.strip_suffix("\n\n").unwrap_or(&text).to_string())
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
        let unaligned = Style { format: Format::Unaligned, ..Style::default() };
        assert_eq!(render(&example(), &unaligned, 0).expect("render"), "id|name|price\n1|apple|1.50\n22|pear|\n(2 rows)\n");
        let semi = Style { format: Format::Unaligned, field_sep: Separator { text: ";".into(), zero: false }, footer: false, ..Style::default() };
        assert_eq!(render(&example(), &semi, 0).expect("render"), "id;name;price\n1;apple;1.50\n22;pear;\n");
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
        let wrapped = Style { format: Format::Wrapped, ..Style::default() };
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
        let wrapped_unknown_width = Style { format: Format::Wrapped, ..Style::default() };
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
