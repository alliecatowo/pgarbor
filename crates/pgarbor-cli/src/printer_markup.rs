use super::{cell_text, footer_line, right_aligned, Style, Table};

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
pub(super) fn latex_tabular(t: &Table, style: &Style) -> String {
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
pub(super) fn latex_longtable(t: &Table, style: &Style) -> String {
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
pub(super) fn latex_vertical(t: &Table, style: &Style) -> String {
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
pub(super) fn troff_tabular(t: &Table, style: &Style) -> String {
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
pub(super) fn troff_vertical(t: &Table, style: &Style) -> String {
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
pub(super) fn with_numeric_locale(t: &Table) -> Table {
    let mut localized = t.clone();
    for row in localized.rows.iter_mut() {
        for (i, cell) in row.iter_mut().enumerate() {
            if right_aligned(t, i)
                && let Some(value) = cell {
                    *value = format_numeric_locale(value);
                }
        }
    }
    localized
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::printer_vertical::csv_field;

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
    use super::super::lines_of;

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
