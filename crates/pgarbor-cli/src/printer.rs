//! Table printing that follows psql 18 `fe_utils/print.c` byte for byte: the aligned and wrapped
//! layouts with every `\pset linestyle` and `\pset border`, and the unaligned layout with its
//! separators. Pure string output; [`crate::table`] keeps the public entry points.
//!
//! The structure mirrors psql: a line style is a [`TextFormat`] (psql `printTextFormat`), the
//! aligned printer measures every column (widest line, newline count, average width), decides the
//! wrap widths, then prints the header lines and the data lines with the same marks psql uses for
//! wrapped (`…`, `.`) and continued (`↵`, `+`) cells.
use crate::ctx::CliError;
use crate::table::{display_width, Expanded, Format, LineStyle, Separator, Style, Table, UniRule, XHeaderWidth};

/// psql `printTextRule`: which horizontal rule a [`LineRule`] describes.
const TOP: usize = 0;
const MIDDLE: usize = 1;
const BOTTOM: usize = 2;
const DATA: usize = 3;

/// psql `printTextLineFormat`: the strings of one kind of line.
#[derive(Clone, Debug, Default)]
struct LineRule {
    hrule: String,
    left: String,
    mid: String,
    right: String,
}

/// psql `printTextFormat`: one complete line style.
#[derive(Clone, Debug, Default)]
pub struct TextFormat {
    rules: [LineRule; 4],
    midvrule_nl: String,
    midvrule_wrap: String,
    midvrule_blank: String,
    header_nl_left: String,
    header_nl_right: String,
    nl_left: String,
    nl_right: String,
    wrap_left: String,
    wrap_right: String,
    wrap_right_border: bool,
}

/// psql `printTextLineWrap`: how a data line continues in its column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Wrap {
    #[default]
    None,
    Wrap,
    Newline,
}

fn text(s: &str) -> String {
    s.to_string()
}

fn ascii_format() -> TextFormat {
    let rule = |h: &str, l: &str, m: &str, r: &str| LineRule { hrule: text(h), left: text(l), mid: text(m), right: text(r) };
    TextFormat {
        rules: [rule("-", "+", "+", "+"), rule("-", "+", "+", "+"), rule("-", "+", "+", "+"), rule("", "|", "|", "|")],
        midvrule_nl: text("|"),
        midvrule_wrap: text("|"),
        midvrule_blank: text("|"),
        header_nl_left: text(" "),
        header_nl_right: text("+"),
        nl_left: text(" "),
        nl_right: text("+"),
        wrap_left: text("."),
        wrap_right: text("."),
        wrap_right_border: true,
    }
}

fn old_ascii_format() -> TextFormat {
    let rule = |h: &str, l: &str, m: &str, r: &str| LineRule { hrule: text(h), left: text(l), mid: text(m), right: text(r) };
    TextFormat {
        rules: [rule("-", "+", "+", "+"), rule("-", "+", "+", "+"), rule("-", "+", "+", "+"), rule("", "|", "|", "|")],
        midvrule_nl: text(":"),
        midvrule_wrap: text(";"),
        midvrule_blank: text(" "),
        header_nl_left: text("+"),
        header_nl_right: text(" "),
        nl_left: text(" "),
        nl_right: text(" "),
        wrap_left: text(" "),
        wrap_right: text(" "),
        wrap_right_border: false,
    }
}

/// psql `refresh_utf8format` with the box-drawing table of `unicode_style`. Indexes: the border,
/// column and header line styles (0 single, 1 double).
fn unicode_format(style: &Style) -> TextFormat {
    let border = style.unicode_border as usize;
    let column = style.unicode_column as usize;
    let header = style.unicode_header as usize;
    let border_style = [
        // up_and_right, vertical, down_and_right, horizontal, down_and_left, left_and_right
        ["└", "│", "┌", "─", "┐", "┘"],
        ["╚", "║", "╔", "═", "╗", "╝"],
    ][border];
    let column_style = [
        // vertical, vertical_and_horizontal[border], up_and_horizontal[border], down_and_horizontal[border]
        ("│", ["┼", "╪"], ["┴", "╧"], ["┬", "╤"]),
        ("║", ["╫", "╬"], ["╨", "╩"], ["╥", "╦"]),
    ][column];
    let row_style = [
        // horizontal, vertical_and_right[border], vertical_and_left[border]
        ("─", ["├", "╟"], ["┤", "╢"]),
        ("═", ["╞", "╠"], ["╡", "╣"]),
    ][header];
    let rule = |h: &str, l: &str, m: &str, r: &str| LineRule { hrule: text(h), left: text(l), mid: text(m), right: text(r) };
    TextFormat {
        rules: [
            rule(border_style[3], border_style[2], column_style.3[border], border_style[4]),
            rule(row_style.0, row_style.1[border], column_style.1[header], row_style.2[border]),
            rule(border_style[3], border_style[0], column_style.2[border], border_style[5]),
            rule("", border_style[1], column_style.0, border_style[1]),
        ],
        midvrule_nl: text(column_style.0),
        midvrule_wrap: text(column_style.0),
        midvrule_blank: text(column_style.0),
        header_nl_left: text(" "),
        header_nl_right: text("↵"),
        nl_left: text(" "),
        nl_right: text("↵"),
        wrap_left: text("…"),
        wrap_right: text("…"),
        wrap_right_border: true,
    }
}

/// psql `get_line_style`: the line style of the aligned layouts.
pub fn text_format(style: &Style) -> TextFormat {
    match style.line_style {
        LineStyle::Ascii => ascii_format(),
        LineStyle::OldAscii => old_ascii_format(),
        LineStyle::Unicode => unicode_format(style),
    }
}

/// The name psql prints for a line style (`\pset linestyle`).
pub fn line_style_name(style: LineStyle) -> &'static str {
    match style {
        LineStyle::Ascii => "ascii",
        LineStyle::OldAscii => "old-ascii",
        LineStyle::Unicode => "unicode",
    }
}

/// `\pset border` as psql stores it (an `unsigned short`) and the value aligned output uses.
pub fn border_value(style: &Style) -> u8 {
    style.border.min(2) as u8
}

/// psql `strlen_max_width`: the longest prefix of `s` whose display width fits in `target`, but
/// at least one character. Returns the byte length and the width taken.
fn fit_width(s: &str, target: usize) -> (usize, usize) {
    let mut width = 0usize;
    let mut bytes = 0usize;
    for ch in s.chars() {
        let mut buf = [0u8; 4];
        let char_width = display_width(ch.encode_utf8(&mut buf));
        if target < width + char_width && width != 0 {
            break;
        }
        width += char_width;
        bytes += ch.len_utf8();
    }
    (bytes, width)
}

/// The lines of one value as psql shows them (`pg_wcsformat`): a newline starts a new line, a tab
/// advances to the next multiple of eight, `\r` and other control characters are escaped. The
/// last line may be empty.
fn lines_of(value: &str) -> Vec<String> {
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

fn line_width(line: &str) -> usize {
    display_width(line)
}

fn pad(out: &mut String, count: usize) {
    for _ in 0..count {
        out.push(' ');
    }
}

fn push_separator(out: &mut String, sep: &Separator) {
    if sep.zero {
        out.push('\0');
    } else {
        out.push_str(&sep.text);
    }
}

/// The data cells of `t` with NULL shown as `\pset null` says.
fn cell_text<'a>(row: &'a [Option<String>], i: usize, null: &'a str) -> &'a str {
    match row.get(i) {
        Some(Some(value)) => value.as_str(),
        _ => null,
    }
}

/// Whether column `i` is printed right aligned (numeric types).
fn right_aligned(t: &Table, i: usize) -> bool {
    t.right_align.get(i).copied().unwrap_or(false)
}

/// Print a horizontal rule (psql `_print_horizontal_line`), with the newline.
fn horizontal_line(out: &mut String, widths: &[usize], border: u8, pos: usize, format: &TextFormat) {
    let rule = &format.rules[pos];
    if border == 1 {
        out.push_str(&rule.hrule);
    } else if border == 2 {
        out.push_str(&rule.left);
        out.push_str(&rule.hrule);
    }
    let n = widths.len();
    for (i, width) in widths.iter().enumerate() {
        for _ in 0..*width {
            out.push_str(&rule.hrule);
        }
        if i + 1 < n {
            if border == 0 {
                out.push(' ');
            } else {
                out.push_str(&rule.hrule);
                out.push_str(&rule.mid);
                out.push_str(&rule.hrule);
            }
        }
    }
    if border == 2 {
        out.push_str(&rule.hrule);
        out.push_str(&rule.right);
    } else if border == 1 {
        out.push_str(&rule.hrule);
    }
    out.push('\n');
}

/// The footer lines of a table: `(N rows)` when `\pset footer` is on, nothing otherwise.
fn footer_line(rows: usize, style: &Style) -> Option<String> {
    if style.footer {
        Some(crate::table::footer_text(rows))
    } else {
        None
    }
}

/// psql `print_aligned_text`: the aligned and wrapped layouts (not expanded).
/// `columns` is the terminal width (0 when unknown, which disables wrapping and `auto`).
pub fn aligned(t: &Table, style: &Style, columns: usize) -> String {
    let format = text_format(style);
    let dformat = &format.rules[DATA];
    let border = border_value(style);
    let ncol = t.headers.len();
    let nrows = t.rows.len();
    let tuples_only = style.tuples_only;
    let null = style.null.as_str();

    let header_lines: Vec<Vec<String>> = t.headers.iter().map(|h| lines_of(h)).collect();
    let mut width_header = vec![0usize; ncol];
    let mut max_width = vec![0usize; ncol];
    let mut max_nl = vec![0usize; ncol];
    for i in 0..ncol {
        let w = header_lines[i].iter().map(|l| line_width(l)).max().unwrap_or(0);
        width_header[i] = w;
        max_width[i] = w;
        max_nl[i] = header_lines[i].len() - 1;
    }
    let mut width_average = vec![0usize; ncol];
    let mut cell_lines: Vec<Vec<Vec<String>>> = Vec::with_capacity(nrows);
    for row in &t.rows {
        let mut line_row = Vec::with_capacity(ncol);
        for i in 0..ncol {
            let lines = lines_of(cell_text(row, i, null));
            let w = lines.iter().map(|l| line_width(l)).max().unwrap_or(0);
            max_width[i] = max_width[i].max(w);
            max_nl[i] = max_nl[i].max(lines.len() - 1);
            width_average[i] += w;
            line_row.push(lines);
        }
        cell_lines.push(line_row);
    }
    if ncol > 0 && nrows > 0 {
        for avg in width_average.iter_mut() {
            *avg /= nrows;
        }
    }

    let mut width_total = match border {
        0 => ncol,
        1 => (ncol * 3).saturating_sub(usize::from(ncol > 0)),
        _ => ncol * 3 + 1,
    };
    let mut total_header_width = width_total;
    for i in 0..ncol {
        width_total += max_width[i];
        total_header_width += width_header[i];
    }
    let mut width_wrap = max_width.clone();

    let output_columns = columns;
    if style.format == Format::Wrapped && output_columns > 0 && output_columns >= total_header_width {
        while width_total > output_columns {
            let mut max_ratio = 0f64;
            let mut worst: Option<usize> = None;
            for i in 0..ncol {
                if width_average[i] != 0 && width_wrap[i] > width_header[i] {
                    let ratio = width_wrap[i] as f64 / width_average[i] as f64 + max_width[i] as f64 * 0.01;
                    if ratio > max_ratio {
                        max_ratio = ratio;
                        worst = Some(i);
                    }
                }
            }
            let Some(worst) = worst else { break };
            width_wrap[worst] -= 1;
            width_total -= 1;
        }
    }

    // Expanded auto: the aligned table is wider than the terminal, so psql prints records.
    if style.expanded == Expanded::Auto && columns > 0 && ncol > 1 && (columns < total_header_width || columns < width_total) {
        return aligned_vertical(t, style, columns);
    }

    let mut out = String::new();
    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        let width = title.split('\n').map(line_width).max().unwrap_or(0);
        if width >= width_total {
            out.push_str(title);
        } else {
            pad(&mut out, (width_total - width) / 2);
            out.push_str(title);
        }
        out.push('\n');
    }

    // wrap state carries from line to line, as in psql (wrap[j + 1] is read before it is set).
    let mut wrap = vec![Wrap::None; ncol];
    if !tuples_only {
        if border == 2 {
            horizontal_line(&mut out, &width_wrap, border, TOP, &format);
        }
        let mut header_done = vec![false; ncol];
        let mut more_col_wrapping = ncol;
        let mut curr_nl_line = 0usize;
        while more_col_wrapping > 0 {
            if border == 2 {
                out.push_str(&dformat.left);
            }
            for i in 0..ncol {
                let this_line = header_lines[i].get(curr_nl_line).map(String::as_str);
                if border != 0 || (!format.wrap_right_border && i > 0) {
                    out.push_str(if curr_nl_line > 0 { &format.header_nl_left } else { " " });
                }
                if !header_done[i] {
                    let line = this_line.unwrap_or("");
                    let nbspace = width_wrap[i].saturating_sub(line_width(line));
                    pad(&mut out, nbspace / 2);
                    out.push_str(line);
                    pad(&mut out, nbspace.div_ceil(2));
                    if header_lines[i].get(curr_nl_line + 1).is_none() {
                        more_col_wrapping -= 1;
                        header_done[i] = true;
                    }
                } else {
                    pad(&mut out, width_wrap[i]);
                }
                if border != 0 || format.wrap_right_border {
                    out.push_str(if !header_done[i] { &format.header_nl_right } else { " " });
                }
                if border != 0 && ncol > 0 && i + 1 < ncol {
                    out.push_str(&dformat.mid);
                }
            }
            curr_nl_line += 1;
            if border == 2 {
                out.push_str(&dformat.right);
            }
            out.push('\n');
        }
        horizontal_line(&mut out, &width_wrap, border, MIDDLE, &format);
    }

    // With no columns there are no cells, so psql prints no data line at all.
    for row in cell_lines.iter().filter(|_| ncol > 0) {
        let mut curr_nl = vec![0usize; ncol];
        let mut bytes_output = vec![0usize; ncol];
        loop {
            let mut more_lines = false;
            if border == 2 {
                out.push_str(&dformat.left);
            }
            for j in 0..ncol {
                let mut chars_to_output = width_wrap[j];
                let finalspaces = border == 2 || (ncol > 0 && j + 1 < ncol);
                if border != 0 {
                    match wrap[j] {
                        Wrap::Wrap => out.push_str(&format.wrap_left),
                        Wrap::Newline => out.push_str(&format.nl_left),
                        Wrap::None => out.push(' '),
                    }
                }
                match row[j].get(curr_nl[j]) {
                    None => {
                        if finalspaces {
                            pad(&mut out, chars_to_output);
                        }
                    }
                    Some(line) => {
                        let rest = &line[bytes_output[j]..];
                        let (bytes, width) = fit_width(rest, chars_to_output);
                        chars_to_output = width.min(width_wrap[j]);
                        if right_aligned(t, j) {
                            pad(&mut out, width_wrap[j] - chars_to_output);
                        }
                        out.push_str(&rest[..bytes]);
                        bytes_output[j] += bytes;
                        if bytes_output[j] < line.len() {
                            more_lines = true;
                        } else {
                            curr_nl[j] += 1;
                            if curr_nl[j] < row[j].len() {
                                more_lines = true;
                            }
                            bytes_output[j] = 0;
                        }
                    }
                }
                wrap[j] = Wrap::None;
                if curr_nl[j] < row[j].len() {
                    if bytes_output[j] != 0 {
                        wrap[j] = Wrap::Wrap;
                    } else if curr_nl[j] != 0 {
                        wrap[j] = Wrap::Newline;
                    }
                }
                if !right_aligned(t, j) && (finalspaces || wrap[j] != Wrap::None) {
                    pad(&mut out, width_wrap[j] - chars_to_output);
                }
                match wrap[j] {
                    Wrap::Wrap => out.push_str(&format.wrap_right),
                    Wrap::Newline => out.push_str(&format.nl_right),
                    Wrap::None => {
                        if border == 2 || (ncol > 0 && j + 1 < ncol) {
                            out.push(' ');
                        }
                    }
                }
                if border != 0 && ncol > 0 && j + 1 < ncol {
                    match wrap[j + 1] {
                        Wrap::Wrap => out.push_str(&format.midvrule_wrap),
                        Wrap::Newline => out.push_str(&format.midvrule_nl),
                        Wrap::None => {
                            if row[j + 1].get(curr_nl[j + 1]).is_none() {
                                out.push_str(&format.midvrule_blank);
                            } else {
                                out.push_str(&dformat.mid);
                            }
                        }
                    }
                }
            }
            if border == 2 {
                out.push_str(&dformat.right);
            }
            out.push('\n');
            if !more_lines {
                break;
            }
        }
    }

    // Footer: psql prints the bottom rule for border 2, the footer and an empty line.
    if border == 2 {
        horizontal_line(&mut out, &width_wrap, border, BOTTOM, &format);
    }
    if !tuples_only {
        if let Some(footer) = footer_line(nrows, style) {
            out.push_str(&footer);
            out.push('\n');
        }
    }
    out.push('\n');
    out
}

/// The `\pset format` name psql prints for a format.
pub fn format_name(format: Format) -> &'static str {
    match format {
        Format::Aligned => "aligned",
        Format::Unaligned => "unaligned",
        Format::Wrapped => "wrapped",
        Format::Csv => "csv",
        Format::Html => "html",
        Format::Asciidoc => "asciidoc",
        Format::Latex => "latex",
        Format::LatexLongtable => "latex-longtable",
        Format::TroffMs => "troff-ms",
    }
}

/// psql `print_unaligned_text`: fields joined by `\pset fieldsep`, records by `\pset recordsep`.
pub fn unaligned(t: &Table, style: &Style) -> String {
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let tuples_only = style.tuples_only;
    let mut out = String::new();
    let mut need_recordsep = false;
    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        out.push_str(title);
        push_separator(&mut out, &style.record_sep);
    }
    if !tuples_only {
        for (i, header) in t.headers.iter().enumerate() {
            if i > 0 {
                push_separator(&mut out, &style.field_sep);
            }
            out.push_str(header);
        }
        need_recordsep = true;
    }
    let mut cell_index = 0usize;
    for row in &t.rows {
        for i in 0..ncol {
            if need_recordsep {
                push_separator(&mut out, &style.record_sep);
                need_recordsep = false;
            }
            out.push_str(cell_text(row, i, null));
            if (cell_index + 1) % ncol != 0 {
                push_separator(&mut out, &style.field_sep);
            } else {
                need_recordsep = true;
            }
            cell_index += 1;
        }
    }
    if let Some(footer) = footer_line(t.rows.len(), style).filter(|_| !tuples_only) {
        if need_recordsep {
            push_separator(&mut out, &style.record_sep);
        }
        out.push_str(&footer);
        need_recordsep = true;
    }
    if need_recordsep {
        if style.record_sep.zero {
            push_separator(&mut out, &style.record_sep);
        } else {
            out.push('\n');
        }
    }
    out
}

/// psql `print_aligned_vertical_line`: one rule or record-name line of the expanded layout.
#[allow(clippy::too_many_arguments)]
fn vertical_line(out: &mut String, style: &Style, format: &TextFormat, record: usize, hwidth: usize, dwidth: usize, output_columns: usize, pos: usize) {
    let lformat = &format.rules[pos];
    let border = border_value(style);
    let xcol = style.xheader_width == XHeaderWidth::Column;
    if border == 2 {
        out.push_str(&lformat.left);
        out.push_str(&lformat.hrule);
    } else if border == 1 {
        out.push_str(&lformat.hrule);
    }
    let mut reclen: i64 = 0;
    if record > 0 {
        let label = if border == 0 { format!("* Record {record}") } else { format!("[ RECORD {record} ]") };
        reclen = label.len() as i64;
        out.push_str(&label);
    }
    if border != 2 {
        reclen += 1;
    }
    if reclen < 0 {
        reclen = 0;
    }
    let fill = if border > 0 { lformat.hrule.as_str() } else { " " };
    for _ in (reclen as usize)..hwidth {
        out.push_str(fill);
    }
    reclen -= hwidth as i64;
    if border > 0 {
        let mut step = || {
            let fire = reclen <= 0;
            reclen -= 1;
            fire
        };
        if step() {
            out.push_str(&lformat.hrule);
        }
        if step() {
            out.push_str(if xcol { &lformat.right } else { &lformat.mid });
        }
        if !xcol && step() {
            out.push_str(&lformat.hrule);
        }
    } else {
        let fire = reclen <= 0;
        reclen -= 1;
        if fire {
            out.push(' ');
        }
    }
    if !xcol {
        let mut dwidth = dwidth;
        let mut output_columns = output_columns;
        if matches!(style.xheader_width, XHeaderWidth::Page | XHeaderWidth::Exact(_)) {
            if let XHeaderWidth::Exact(n) = style.xheader_width {
                output_columns = n.max(0) as usize;
            }
            if output_columns > 0 {
                let room = output_columns as i64 - hwidth as i64;
                let limit = match border {
                    0 => room,
                    1 => room - 3,
                    _ => room - 7,
                };
                dwidth = dwidth.min(limit.max(0) as usize);
            }
        }
        if reclen < 0 {
            reclen = 0;
        }
        if dwidth < reclen as usize {
            dwidth = reclen as usize;
        }
        for _ in (reclen as usize)..dwidth {
            out.push_str(fill);
        }
        if border == 2 {
            out.push_str(&lformat.hrule);
            out.push_str(&lformat.right);
        }
    }
    out.push('\n');
}

/// psql `print_aligned_vertical`: the expanded (`\x`) layout, one record per row.
pub fn aligned_vertical(t: &Table, style: &Style, output_columns: usize) -> String {
    let format = text_format(style);
    let dformat = &format.rules[DATA];
    let border = border_value(style);
    let old = style.line_style == LineStyle::OldAscii;
    let ncol = t.headers.len();
    let nrows = t.rows.len();
    let tuples_only = style.tuples_only;
    let null = style.null.as_str();
    let mut out = String::new();
    if t.rows.is_empty() || ncol == 0 {
        if !tuples_only {
            if let Some(footer) = footer_line(t.rows.len(), style) {
                out.push_str(&footer);
                out.push('\n');
            }
        }
        out.push('\n');
        return out;
    }
    let header_lines: Vec<Vec<String>> = t.headers.iter().map(|h| lines_of(h)).collect();
    let mut hwidth = 0usize;
    let mut hmultiline = false;
    for lines in &header_lines {
        hwidth = hwidth.max(lines.iter().map(|l| line_width(l)).max().unwrap_or(0));
        hmultiline |= lines.len() > 1;
    }
    let cells: Vec<Vec<String>> = t.rows.iter().flat_map(|row| (0..ncol).map(move |i| (row, i))).map(|(row, i)| lines_of(cell_text(row, i, null))).collect();
    let mut dwidth = 0usize;
    let mut dmultiline = false;
    for lines in &cells {
        dwidth = dwidth.max(lines.iter().map(|l| line_width(l)).max().unwrap_or(0));
        dmultiline |= lines.len() > 1;
    }

    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        out.push_str(title);
        out.push('\n');
    }

    let output_columns = output_columns;
    let mut swidth: i64;
    let mut dwidth_final = dwidth as i64;
    // The widths of the record layout (psql `print_aligned_vertical`, aligned and wrapped only).
    if style.format == Format::Wrapped || style.format == Format::Aligned {
        swidth = match border {
            0 => 1 + i64::from(hmultiline),
            1 => 3 + i64::from(hmultiline && old),
            _ => 7,
        };
        if dmultiline && border < 2 && !old {
            swidth += 1;
        }
        let mut rwidth: i64 = 0;
        if !tuples_only {
            rwidth = if nrows > 0 { 1 + (nrows as f64).log10() as i64 } else { 0 };
            rwidth += match border {
                0 => 9,
                1 => 12,
                _ => 15,
            };
        }
        let mut dmulti = dmultiline;
        loop {
            let mut width = hwidth as i64 + swidth + dwidth as i64;
            if width < rwidth {
                width = rwidth;
            }
            let newdwidth = if style.format == Format::Wrapped && output_columns > 0 {
                let mut min_width = hwidth as i64 + swidth + 3;
                if min_width < rwidth {
                    min_width = rwidth;
                }
                let oc = output_columns as i64;
                if oc >= width {
                    width - hwidth as i64 - swidth
                } else if oc < min_width {
                    min_width - hwidth as i64 - swidth
                } else {
                    oc - hwidth as i64 - swidth
                }
            } else {
                width - hwidth as i64 - swidth
            };
            if newdwidth < dwidth as i64 && !dmulti && border < 2 && !old {
                dmulti = true;
                swidth += 1;
            } else {
                dwidth_final = newdwidth;
                break;
            }
        }
    }
    let dwidth = dwidth_final.max(0) as usize;

    let mut record = 0usize;
    for (i, lines) in cells.iter().enumerate() {
        let col = i % ncol;
        if col == 0 {
            let pos = if i == 0 { TOP } else { MIDDLE };
            let mut lhwidth = hwidth;
            if border < 2 && hmultiline && old {
                lhwidth += 1;
            }
            if !tuples_only {
                record += 1;
                vertical_line(&mut out, style, &format, record, lhwidth, dwidth, output_columns, pos);
            } else if i != 0 || border == 2 {
                vertical_line(&mut out, style, &format, 0, lhwidth, dwidth, output_columns, pos);
            }
        }
        let hl = &header_lines[col];
        let mut dline = 0usize;
        let mut hline = 0usize;
        let mut dcomplete = false;
        let mut hcomplete = false;
        let mut offset = 0usize;
        let mut chars_to_output: i64 = line_width(lines[0].as_str()) as i64;
        while !dcomplete || !hcomplete {
            if border == 2 {
                out.push_str(&dformat.left);
            }
            if !hcomplete {
                if border == 2 || (hmultiline && old) {
                    out.push_str(if hline > 0 { &format.header_nl_left } else { " " });
                }
                let line = hl[hline].as_str();
                let taken = line_width(line);
                out.push_str(line);
                let sw = hwidth as i64 - taken as i64;
                if sw > 0 {
                    pad(&mut out, sw as usize);
                }
                if hline + 1 < hl.len() {
                    if border > 0 || (hmultiline && !old) {
                        out.push_str(&format.header_nl_right);
                    }
                    hline += 1;
                } else {
                    if border > 0 || (hmultiline && !old) {
                        out.push(' ');
                    }
                    hcomplete = true;
                }
            } else {
                let mut sw = hwidth + border as usize;
                if border < 2 && hmultiline && old {
                    sw += 1;
                }
                if border == 0 && !old && hmultiline {
                    sw += 1;
                }
                pad(&mut out, sw);
            }
            if border > 0 {
                if offset > 0 {
                    out.push_str(&format.midvrule_wrap);
                } else if dline == 0 {
                    out.push_str(&dformat.mid);
                } else {
                    out.push_str(&format.midvrule_nl);
                }
            }
            if !dcomplete {
                let text_line = lines[dline].as_str();
                let (bytes, taken) = fit_width(&text_line[offset..], dwidth);
                let mut swidth_d = dwidth as i64;
                out.push_str(if offset == 0 { " " } else { &format.wrap_left });
                out.push_str(&text_line[offset..offset + bytes]);
                chars_to_output -= taken as i64;
                offset += bytes;
                swidth_d -= taken as i64;
                if chars_to_output != 0 {
                    if border > 1 || (dmultiline && !old) {
                        if swidth_d > 0 {
                            pad(&mut out, swidth_d as usize);
                        }
                        out.push_str(&format.wrap_right);
                    }
                } else if dline + 1 < lines.len() {
                    if border > 1 || (dmultiline && !old) {
                        if swidth_d > 0 {
                            pad(&mut out, swidth_d as usize);
                        }
                        out.push_str(&format.nl_right);
                    }
                    dline += 1;
                    offset = 0;
                    chars_to_output = line_width(lines[dline].as_str()) as i64;
                } else {
                    if border > 1 {
                        if swidth_d > 0 {
                            pad(&mut out, swidth_d as usize);
                        }
                        out.push(' ');
                    }
                    dcomplete = true;
                }
                if border == 2 {
                    out.push_str(&dformat.right);
                }
                out.push('\n');
            } else {
                if border < 2 {
                    out.push('\n');
                } else {
                    pad(&mut out, dwidth);
                    out.push(' ');
                    out.push_str(&dformat.right);
                    out.push('\n');
                }
            }
        }
    }
    if border == 2 {
        vertical_line(&mut out, style, &format, 0, hwidth, dwidth, output_columns, BOTTOM);
    }
    // psql prints only explicit footers in the expanded layout: the row count is not printed.
    out.push('\n');
    out
}

/// psql `print_unaligned_vertical`: `\a` with `\x`, one `name|value` line per column.
pub fn unaligned_vertical(t: &Table, style: &Style) -> String {
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let tuples_only = style.tuples_only;
    let mut out = String::new();
    let mut need_recordsep = false;
    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        out.push_str(title);
        need_recordsep = true;
    }
    let mut index = 0usize;
    for row in &t.rows {
        for i in 0..ncol {
            if need_recordsep {
                push_separator(&mut out, &style.record_sep);
                push_separator(&mut out, &style.record_sep);
                need_recordsep = false;
            }
            out.push_str(&t.headers[i]);
            push_separator(&mut out, &style.field_sep);
            out.push_str(cell_text(row, i, null));
            if (index + 1) % ncol != 0 {
                push_separator(&mut out, &style.record_sep);
            } else {
                need_recordsep = true;
            }
            index += 1;
        }
    }
    if need_recordsep {
        if style.record_sep.zero {
            push_separator(&mut out, &style.record_sep);
        } else {
            out.push('\n');
        }
    }
    out
}

/// Print a table the way psql's `printTable` does for the format and `\x` of `style`.
pub fn print_table(table: &Table, style: &Style, columns: usize) -> Result<String, CliError> {
    // Every format has its printer; the result is the text psql writes for the table.
    let localized = style.numeric_locale.then(|| with_numeric_locale(table));
    let t = localized.as_ref().unwrap_or(table);
    let expanded_on = style.expanded == Expanded::On;
    match style.format {
        Format::Aligned | Format::Wrapped => Ok(if expanded_on { aligned_vertical(t, style, columns) } else { aligned(t, style, columns) }),
        Format::Unaligned => Ok(if expanded_on { unaligned_vertical(t, style) } else { unaligned(t, style) }),
        Format::Csv => Ok(csv(t, style)),
        Format::Html => Ok(html(t, style)),
        Format::Asciidoc => Ok(asciidoc(t, style)),
        Format::TroffMs if style.expanded == Expanded::On => Ok(troff_vertical(t, style)),
        Format::TroffMs => Ok(troff_tabular(t, style)),
        Format::Latex if style.expanded == Expanded::On => Ok(latex_vertical(t, style)),
        Format::Latex => Ok(latex_tabular(t, style)),
        Format::LatexLongtable if style.expanded == Expanded::On => Ok(latex_vertical(t, style)),
        Format::LatexLongtable => Ok(latex_longtable(t, style)),
    }
}

/// psql `csv_print_field`: a field is quoted when it holds the separator, a quote or a line break,
/// is `\.`, or the separator is a backslash or a dot. Quotes inside are doubled.
fn csv_field(out: &mut String, field: &str, sep: u8) {
    let sep = sep as char;
    let needs_quotes = field.contains(sep) || field.contains(['\r', '\n', '"']) || field == "\\." || sep == '\\' || sep == '.';
    if needs_quotes {
        out.push('"');
        out.push_str(&field.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(field);
    }
}

/// psql `print_csv_text` and `print_csv_vertical` (`\pset format csv`): the header unless
/// tuples only, one line per row, fields separated by `\pset csv_fieldsep`. No footer or title.
pub fn csv(t: &Table, style: &Style) -> String {
    let sep = style.csv_field_sep;
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let mut out = String::new();
    if style.expanded == Expanded::On {
        for row in &t.rows {
            for i in 0..ncol {
                csv_field(&mut out, &t.headers[i], sep);
                out.push(sep as char);
                csv_field(&mut out, cell_text(row, i, null), sep);
                out.push('\n');
            }
        }
        return out;
    }
    if !style.tuples_only {
        for (i, header) in t.headers.iter().enumerate() {
            if i > 0 {
                out.push(sep as char);
            }
            csv_field(&mut out, header, sep);
        }
        out.push('\n');
    }
    for row in &t.rows {
        for i in 0..ncol {
            csv_field(&mut out, cell_text(row, i, null), sep);
            out.push(if i + 1 < ncol { sep as char } else { '\n' });
        }
    }
    out
}

/// psql `html_escaped_print`: `&`, `<`, `>`, `"` escaped, a newline is `<br />`, leading blanks
/// are `&nbsp;`.
fn html_escape(out: &mut String, input: &str) {
    let mut leading = true;
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' => out.push_str("<br />\n"),
            '"' => out.push_str("&quot;"),
            ' ' => out.push_str(if leading { "&nbsp;" } else { " " }),
            c => out.push(c),
        }
        if c != ' ' {
            leading = false;
        }
    }
}

/// A value that is only blanks or tabs (psql shows it as `&nbsp; `).
fn html_blank(value: &str) -> bool {
    value.chars().all(|c| c == ' ' || c == '\t')
}

/// psql `print_html_text` and `print_html_vertical` (`\pset format html`, `\x` for records).
pub fn html(t: &Table, style: &Style) -> String {
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let tuples_only = style.tuples_only;
    let vertical = style.expanded == Expanded::On;
    let mut out = format!("<table border=\"{}\"", style.border);
    if let Some(attr) = &style.table_attr {
        out.push(' ');
        out.push_str(attr);
    }
    out.push_str(">\n");
    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        out.push_str("  <caption>");
        html_escape(&mut out, title);
        out.push_str("</caption>\n");
    }
    if vertical {
        let mut record = 1usize;
        for row in &t.rows {
            for i in 0..ncol {
                if i == 0 {
                    if tuples_only {
                        out.push_str("\n  <tr><td colspan=\"2\">&nbsp;</td></tr>\n");
                    } else {
                        out.push_str(&format!("\n  <tr><td colspan=\"2\" align=\"center\">Record {record}</td></tr>\n"));
                        record += 1;
                    }
                }
                out.push_str("  <tr valign=\"top\">\n    <th>");
                html_escape(&mut out, &t.headers[i]);
                out.push_str("</th>\n");
                out.push_str(if right_aligned(t, i) { "    <td align=\"right\">" } else { "    <td align=\"left\">" });
                let value = cell_text(row, i, null);
                if html_blank(value) {
                    out.push_str("&nbsp; ");
                } else {
                    html_escape(&mut out, value);
                }
                out.push_str("</td>\n  </tr>\n");
            }
        }
        // Only explicit footers are printed in the expanded layout, and there are none.
        out.push_str("</table>\n\n");
        return out;
    }
    if !tuples_only {
        out.push_str("  <tr>\n");
        for header in &t.headers {
            out.push_str("    <th align=\"center\">");
            html_escape(&mut out, header);
            out.push_str("</th>\n");
        }
        out.push_str("  </tr>\n");
    }
    for row in &t.rows {
        out.push_str("  <tr valign=\"top\">\n");
        for i in 0..ncol {
            out.push_str(if right_aligned(t, i) { "    <td align=\"right\">" } else { "    <td align=\"left\">" });
            let value = cell_text(row, i, null);
            if html_blank(value) {
                out.push_str("&nbsp; ");
            } else {
                html_escape(&mut out, value);
            }
            out.push_str("</td>\n");
        }
        out.push_str("  </tr>\n");
    }
    out.push_str("</table>\n");
    if let Some(footer) = footer_line(t.rows.len(), style).filter(|_| !tuples_only) {
        out.push_str("<p>");
        html_escape(&mut out, &footer);
        out.push_str("<br />\n</p>");
    }
    out.push('\n');
    out
}

/// The frame and grid attributes of the asciidoc and troff-free table tags, by `\pset border`.
fn asciidoc_frame(border: u16) -> &'static str {
    match border {
        0 => ",frame=\"none\",grid=\"none\"",
        1 => ",frame=\"none\"",
        2 => ",frame=\"all\",grid=\"all\"",
        _ => "",
    }
}

/// psql `asciidoc_escaped_print`: a bar is written `\|`.
fn asciidoc_escape(out: &mut String, input: &str) {
    for c in input.chars() {
        if c == '|' {
            out.push_str("\\|");
        } else {
            out.push(c);
        }
    }
}

/// psql `print_asciidoc_text` and `print_asciidoc_vertical` (`\pset format asciidoc`).
pub fn asciidoc(t: &Table, style: &Style) -> String {
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let tuples_only = style.tuples_only;
    let mut out = String::from("\n");
    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        out.push('.');
        out.push_str(title);
        out.push('\n');
    }
    if style.expanded == Expanded::On {
        out.push_str("[cols=\"h,l\"");
        out.push_str(asciidoc_frame(style.border));
        out.push_str("]\n|====\n");
        let mut record = 1usize;
        for row in &t.rows {
            for i in 0..ncol {
                if i == 0 {
                    if tuples_only {
                        out.push_str("2+|\n");
                    } else {
                        out.push_str(&format!("2+^|Record {record}\n"));
                        record += 1;
                    }
                }
                out.push_str("<l|");
                asciidoc_escape(&mut out, &t.headers[i]);
                out.push_str(if right_aligned(t, i) { " >l|" } else { " <l|" });
                let value = cell_text(row, i, null);
                if value.chars().all(|c| c == ' ' || c == '\t') {
                    out.push(' ');
                } else {
                    asciidoc_escape(&mut out, value);
                }
                out.push('\n');
            }
        }
        out.push_str("|====\n");
        // The expanded layout prints no footer block: psql has only explicit footers there.
        return out;
    } else {
        out.push_str(if tuples_only { "[cols=\"" } else { "[options=\"header\",cols=\"" });
        for i in 0..ncol {
            if i > 0 {
                out.push(',');
            }
            out.push_str(if right_aligned(t, i) { ">l" } else { "<l" });
        }
        out.push('"');
        out.push_str(asciidoc_frame(style.border));
        out.push_str("]\n|====\n");
        if !tuples_only {
            for (i, header) in t.headers.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                out.push_str("^l|");
                asciidoc_escape(&mut out, header);
            }
            out.push('\n');
        }
        for row in &t.rows {
            for i in 0..ncol {
                if i > 0 {
                    out.push(' ');
                }
                out.push('|');
                let value = cell_text(row, i, null);
                if value.chars().all(|c| c == ' ' || c == '\t') {
                    if i + 1 != ncol {
                        out.push(' ');
                    }
                } else {
                    asciidoc_escape(&mut out, value);
                }
                if i + 1 == ncol {
                    out.push('\n');
                }
            }
        }
        out.push_str("|====\n");
    }
    if let Some(footer) = footer_line(t.rows.len(), style).filter(|_| !tuples_only) {
        out.push_str("\n....\n");
        out.push_str(&footer);
        out.push_str("\n....\n");
    }
    out
}

/// psql `latex_escaped_print`: LaTeX special characters are written as their commands, a newline
/// as a line break.
fn latex_escape(out: &mut String, input: &str) {
    for c in input.chars() {
        match c {
            '#' => out.push_str("\\#"),
            '$' => out.push_str("\\$"),
            '%' => out.push_str("\\%"),
            '&' => out.push_str("\\&"),
            '<' => out.push_str("\\textless{}"),
            '>' => out.push_str("\\textgreater{}"),
            '\\' => out.push_str("\\textbackslash{}"),
            '^' => out.push_str("\\^{}"),
            '_' => out.push_str("\\_"),
            '{' => out.push_str("\\{"),
            '|' => out.push_str("\\textbar{}"),
            '}' => out.push_str("\\}"),
            '~' => out.push_str("\\~{}"),
            '\n' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
}

/// psql `print_latex_text`: a `tabular` with the border rules, the title as a centred block.
fn latex_tabular(t: &Table, style: &Style) -> String {
    let border = style.border.min(3);
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let tuples_only = style.tuples_only;
    let mut out = String::new();
    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        out.push_str("\\begin{center}\n");
        latex_escape(&mut out, title);
        out.push_str("\n\\end{center}\n\n");
    }
    out.push_str("\\begin{tabular}{");
    if border >= 2 {
        out.push_str("| ");
    }
    for i in 0..ncol {
        out.push(if right_aligned(t, i) { 'r' } else { 'l' });
        if border != 0 && i + 1 < ncol {
            out.push_str(" | ");
        }
    }
    if border >= 2 {
        out.push_str(" |");
    }
    out.push_str("}\n");
    if !tuples_only && border >= 2 {
        out.push_str("\\hline\n");
    }
    if !tuples_only {
        for (i, header) in t.headers.iter().enumerate() {
            if i > 0 {
                out.push_str(" & ");
            }
            out.push_str("\\textit{");
            latex_escape(&mut out, header);
            out.push('}');
        }
        out.push_str(" \\\\\n");
        out.push_str("\\hline\n");
    }
    for row in &t.rows {
        for i in 0..ncol {
            latex_escape(&mut out, cell_text(row, i, null));
            if i + 1 == ncol {
                out.push_str(" \\\\\n");
                if border == 3 {
                    out.push_str("\\hline\n");
                }
            } else {
                out.push_str(" & ");
            }
        }
    }
    if border == 2 {
        out.push_str("\\hline\n");
    }
    out.push_str("\\end{tabular}\n\n\\noindent ");
    if let Some(footer) = footer_line(t.rows.len(), style).filter(|_| !tuples_only) {
        latex_escape(&mut out, &footer);
        out.push_str(" \\\\\n");
    }
    out.push('\n');
    out
}

/// psql `print_latex_longtable_text`: a `longtable` with the header repeated on each page. A
/// `\pset tableattr` of widths gives the left columns `p{width}` columns, in order.
fn latex_longtable(t: &Table, style: &Style) -> String {
    let border = style.border.min(3);
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let tuples_only = style.tuples_only;
    let mut out = String::new();
    out.push_str("\\begin{longtable}{");
    if border >= 2 {
        out.push_str("| ");
    }
    let attr = style.table_attr.as_deref();
    let is_ws = |c: char| c == ' ' || c == '\t' || c == '\n';
    let mut next = 0usize;
    let mut last: Option<usize> = None;
    for i in 0..ncol {
        match attr {
            Some(attr) if !right_aligned(t, i) => {
                next += attr[next..].len() - attr[next..].trim_start_matches(is_ws).len();
                if next < attr.len() {
                    let word_len = attr[next..].find(is_ws).unwrap_or(attr.len() - next);
                    out.push_str("p{");
                    out.push_str(&attr[next..next + word_len]);
                    out.push_str("\\textwidth}");
                    last = Some(next);
                    next += word_len;
                } else if let Some(start) = last {
                    let word_len = attr[start..].find(is_ws).unwrap_or(attr.len() - start);
                    out.push_str("p{");
                    out.push_str(&attr[start..start + word_len]);
                    out.push_str("\\textwidth}");
                } else {
                    out.push('l');
                }
            }
            _ => out.push(if right_aligned(t, i) { 'r' } else { 'l' }),
        }
        if border != 0 && i + 1 < ncol {
            out.push_str(" | ");
        }
    }
    if border >= 2 {
        out.push_str(" |");
    }
    out.push_str("}\n");
    if !tuples_only {
        if border >= 2 {
            out.push_str("\\toprule\n");
        }
        let header_row = |out: &mut String| {
            for (i, header) in t.headers.iter().enumerate() {
                if i > 0 {
                    out.push_str(" & ");
                }
                out.push_str("\\small\\textbf{\\textit{");
                latex_escape(out, header);
                out.push_str("}}");
            }
            out.push_str(" \\\\\n");
        };
        header_row(&mut out);
        out.push_str("\\midrule\n\\endfirsthead\n");
        if border >= 2 {
            out.push_str("\\toprule\n");
        }
        header_row(&mut out);
        if border != 3 {
            out.push_str("\\midrule\n");
        }
        out.push_str("\\endhead\n");
        if let Some(title) = style.title.as_deref() {
            if border == 2 {
                out.push_str("\\bottomrule\n");
            }
            out.push_str("\\caption[");
            latex_escape(&mut out, title);
            out.push_str(" (Continued)]{");
            latex_escape(&mut out, title);
            out.push_str("}\n\\endfoot\n");
            if border == 2 {
                out.push_str("\\bottomrule\n");
            }
            out.push_str("\\caption[");
            latex_escape(&mut out, title);
            out.push_str("]{");
            latex_escape(&mut out, title);
            out.push_str("}\n\\endlastfoot\n");
        } else if border >= 2 {
            out.push_str("\\bottomrule\n\\endfoot\n");
            out.push_str("\\bottomrule\n\\endlastfoot\n");
        }
    }
    for row in &t.rows {
        for i in 0..ncol {
            if i != 0 {
                out.push_str("\n&\n");
            }
            out.push_str("\\raggedright{");
            latex_escape(&mut out, cell_text(row, i, null));
            out.push('}');
            if i + 1 == ncol {
                out.push_str(" \\tabularnewline\n");
                if border == 3 {
                    out.push_str(" \\hline\n");
                }
            }
        }
    }
    out.push_str("\\end{longtable}\n");
    out
}

/// psql `print_latex_vertical`: the expanded layout, one `Record` block per row.
fn latex_vertical(t: &Table, style: &Style) -> String {
    let border = style.border.min(2);
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let tuples_only = style.tuples_only;
    let mut out = String::new();
    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        out.push_str("\\begin{center}\n");
        latex_escape(&mut out, title);
        out.push_str("\n\\end{center}\n\n");
    }
    out.push_str("\\begin{tabular}{");
    out.push_str(match border {
        0 => "cl",
        1 => "c|l",
        _ => "|c|l|",
    });
    out.push_str("}\n");
    let mut record = 1usize;
    for row in &t.rows {
        for i in 0..ncol {
            if i == 0 {
                if !tuples_only {
                    if border == 2 {
                        out.push_str("\\hline\n");
                        out.push_str(&format!("\\multicolumn{{2}}{{|c|}}{{\\textit{{Record {record}}}}} \\\\\n"));
                    } else {
                        out.push_str(&format!("\\multicolumn{{2}}{{c}}{{\\textit{{Record {record}}}}} \\\\\n"));
                    }
                    record += 1;
                }
                if border >= 1 {
                    out.push_str("\\hline\n");
                }
            }
            latex_escape(&mut out, &t.headers[i]);
            out.push_str(" & ");
            latex_escape(&mut out, cell_text(row, i, null));
            out.push_str(" \\\\\n");
        }
    }
    if border == 2 {
        out.push_str("\\hline\n");
    }
    out.push_str("\\end{tabular}\n\n\\noindent ");
    out.push('\n');
    out
}

/// psql `troff_ms_escaped_print`: a backslash is written `\(rs`.
fn troff_escape(out: &mut String, input: &str) {
    for c in input.chars() {
        if c == '\\' {
            out.push_str("\\(rs");
        } else {
            out.push(c);
        }
    }
}

/// psql `print_troff_ms_text`: a `tbl` table in `.TS`/`.TE`, cells separated by tabs.
fn troff_tabular(t: &Table, style: &Style) -> String {
    let border = style.border.min(2);
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let tuples_only = style.tuples_only;
    let mut out = String::new();
    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        out.push_str(".LP\n.DS C\n");
        troff_escape(&mut out, title);
        out.push_str("\n.DE\n");
    }
    out.push_str(".LP\n.TS\n");
    out.push_str(if border == 2 { "center box;\n" } else { "center;\n" });
    for i in 0..ncol {
        out.push(if right_aligned(t, i) { 'r' } else { 'l' });
        if border > 0 && i + 1 < ncol {
            out.push_str(" | ");
        }
    }
    out.push_str(".\n");
    if !tuples_only {
        for (i, header) in t.headers.iter().enumerate() {
            if i > 0 {
                out.push('\t');
            }
            out.push_str("\\fI");
            troff_escape(&mut out, header);
            out.push_str("\\fP");
        }
        out.push_str("\n_\n");
    }
    for row in &t.rows {
        for i in 0..ncol {
            troff_escape(&mut out, cell_text(row, i, null));
            out.push(if i + 1 == ncol { '\n' } else { '\t' });
        }
    }
    out.push_str(".TE\n.DS L\n");
    if let Some(footer) = footer_line(t.rows.len(), style).filter(|_| !tuples_only) {
        troff_escape(&mut out, &footer);
        out.push('\n');
    }
    out.push_str(".DE\n");
    out
}

/// psql `print_troff_ms_vertical`: the expanded layout, a two-column table per record.
fn troff_vertical(t: &Table, style: &Style) -> String {
    let border = style.border.min(2);
    let null = style.null.as_str();
    let ncol = t.headers.len();
    let tuples_only = style.tuples_only;
    let mut out = String::new();
    if let Some(title) = style.title.as_deref().filter(|_| !tuples_only) {
        out.push_str(".LP\n.DS C\n");
        troff_escape(&mut out, title);
        out.push_str("\n.DE\n");
    }
    out.push_str(".LP\n.TS\n");
    out.push_str(if border == 2 { "center box;\n" } else { "center;\n" });
    if tuples_only {
        out.push_str("c l;\n");
    }
    // 0 none, 1 record header, 2 body: the format line is written when the format changes.
    let mut current = 0u8;
    let mut record = 1usize;
    for row in &t.rows {
        for i in 0..ncol {
            if i == 0 {
                if !tuples_only {
                    if current != 1 {
                        if border == 2 && record > 1 {
                            out.push_str("_\n");
                        }
                        if current != 0 {
                            out.push_str(".T&\n");
                        }
                        out.push_str("c s.\n");
                        current = 1;
                    }
                    out.push_str(&format!("\\fIRecord {record}\\fP\n"));
                    record += 1;
                }
                if border >= 1 {
                    out.push_str("_\n");
                }
            }
            if !tuples_only && current != 2 {
                if current != 0 {
                    out.push_str(".T&\n");
                }
                out.push_str(if border != 1 { "c l.\n" } else { "c | l.\n" });
                current = 2;
            }
            troff_escape(&mut out, &t.headers[i]);
            out.push('\t');
            troff_escape(&mut out, cell_text(row, i, null));
            out.push('\n');
        }
    }
    out.push_str(".TE\n.DS L\n");
    out.push_str(".DE\n");
    out
}

/// psql `format_numeric_locale` with the C locale's separators (`,` for thousands, `.` for the
/// decimal point, groups of three): a value made only of numeric characters gets its integer
/// digits grouped from the left, the first group being the remainder of the digit count.
fn format_numeric_locale(value: &str) -> String {
    if !value.chars().all(|c| "0123456789+-.eE".contains(c)) {
        return value.to_string();
    }
    let (sign, rest) = match value.as_bytes().first() {
        Some(b'-') | Some(b'+') => value.split_at(1),
        _ => ("", value),
    };
    let int_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    let (digits, tail) = rest.split_at(int_len);
    let mut out = String::from(sign);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (int_len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out.push_str(tail);
    out
}

/// The table with `\pset numericlocale` applied: numeric columns show grouped digits.
fn with_numeric_locale(t: &Table) -> Table {
    let mut localized = t.clone();
    for row in localized.rows.iter_mut() {
        for (i, cell) in row.iter_mut().enumerate() {
            if right_aligned(t, i) {
                if let Some(value) = cell {
                    *value = format_numeric_locale(value);
                }
            }
        }
    }
    localized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_locale_groups_integer_digits_from_the_left() {
        assert_eq!(format_numeric_locale("1234567"), "1,234,567");
        assert_eq!(format_numeric_locale("-1234.5"), "-1,234.5");
        assert_eq!(format_numeric_locale("1e7"), "1e7");
        assert_eq!(format_numeric_locale("abc"), "abc");
    }

    #[test]
    fn csv_quotes_a_field_with_the_separator_and_doubles_quotes() {
        let mut out = String::new();
        csv_field(&mut out, "a;b", b';');
        out.push(';');
        csv_field(&mut out, "say \"hi\"", b';');
        assert_eq!(out, "\"a;b\";\"say \"\"hi\"\"\"");
    }
}

#[cfg(test)]
mod tab_tests {
    use super::lines_of;

    #[test]
    fn a_tab_advances_to_the_next_multiple_of_eight_columns() {
        // PostgreSQL 18.6, psql: E'a\tb' is shown as "a", seven spaces, "b"; a tab at a stop takes eight.
        assert_eq!(lines_of("a\tb"), vec!["a       b".to_owned()]);
        assert_eq!(lines_of("\t"), vec![" ".repeat(8)]);
        assert_eq!(lines_of("12345678\tx"), vec![format!("12345678{}x", " ".repeat(8))]);
        assert_eq!(lines_of("\u{e9}\tx"), vec!["\u{e9}       x".to_owned()]);
    }

    #[test]
    fn a_cell_of_many_tabs_is_expanded_in_linear_time() {
        let shown = lines_of(&"\t".repeat(50_000)).pop().unwrap();
        assert_eq!(shown.len(), 8 * 50_000);
    }
}
