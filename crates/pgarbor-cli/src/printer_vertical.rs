use super::printer_markup::{
    latex_longtable, latex_tabular, latex_vertical, troff_tabular, troff_vertical,
    with_numeric_locale,
};
use super::{
    aligned, border_value, cell_text, fit_width, footer_line, line_width, lines_of, pad,
    push_separator, right_aligned, text_format, unaligned, CliError, Expanded, Format, LineStyle,
    Style, Table, TextFormat, XHeaderWidth, BOTTOM, DATA, MIDDLE, TOP,
};

struct VerticalRule {
    record: usize,
    hwidth: usize,
    dwidth: usize,
    output_columns: usize,
    pos: usize,
}

/// psql `print_aligned_vertical_line`: one rule or record-name line of the expanded layout.
fn vertical_line(out: &mut String, style: &Style, format: &TextFormat, rule: VerticalRule) {
    let VerticalRule { record, hwidth, dwidth, output_columns, pos } = rule;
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
        if !tuples_only
            && let Some(footer) = footer_line(t.rows.len(), style) {
                out.push_str(&footer);
                out.push('\n');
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
                vertical_line(&mut out, style, &format, VerticalRule { record, hwidth: lhwidth, dwidth, output_columns, pos });
            } else if i != 0 || border == 2 {
                vertical_line(&mut out, style, &format, VerticalRule { record: 0, hwidth: lhwidth, dwidth, output_columns, pos });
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
        vertical_line(&mut out, style, &format, VerticalRule { record: 0, hwidth, dwidth, output_columns, pos: BOTTOM });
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
            if !(index + 1).is_multiple_of(ncol) {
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
pub(super) fn csv_field(out: &mut String, field: &str, sep: u8) {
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
