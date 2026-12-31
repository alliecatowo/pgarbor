//! Streaming RFC 4180 CSV/TSV parsing and header normalization helpers for `file_scan`.

use std::collections::HashMap;

use pgarbor_common::{PgError, Result, SqlState};

use crate::json::Jsonb;

fn check_csv_delimiter(delimiter: char) -> Result<()> {
    if matches!(delimiter, '"' | '\r' | '\n' | '\0') {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "CSV delimiter cannot be a quote, newline, or NUL character"));
    }
    Ok(())
}

/// Parse RFC 4180 CSV/TSV content into JSONB objects keyed by the header row.
pub fn parse_csv_rows(content: &str, delimiter: char) -> Result<Vec<Jsonb>> {
    let (_headers, rows) = parse_csv_table(content, delimiter)?;
    Ok(rows)
}

/// Parse RFC 4180 CSV/TSV content, returning both normalized header names and row objects.
pub fn parse_csv_table(content: &str, delimiter: char) -> Result<(Vec<String>, Vec<Jsonb>)> {
    let mut parser = CsvStream::new(delimiter)?;
    let mut header_info: Option<(Vec<String>, HashMap<String, usize>)> = None;
    let mut rows = Vec::new();
    let mut data_idx: usize = 0;
    let mut emit = |rec: Vec<String>| -> Result<()> {
        if let Some((headers, seen)) = &header_info {
            rows.push(csv_record_to_jsonb(headers, seen, &rec, data_idx + 2)?);
            data_idx += 1;
        } else {
            header_info = Some(normalize_headers_with_seen(&rec)?);
        }
        Ok(())
    };
    parser.feed(content, &mut emit)?;
    parser.finish(&mut emit)?;
    Ok((header_info.map_or_else(Vec::new, |(h, _)| h), rows))
}

pub(super) fn reject_nul_in_value(s: &str, line: usize) -> Result<()> {
    if s.contains('\0') {
        return Err(PgError::new(SqlState(*b"22P05"), format!("CSV field on line {line} contains unsupported NUL byte")));
    }
    Ok(())
}

fn unique_key(base: String, seen: &mut HashMap<String, usize>) -> String {
    if let Some(&existing_count) = seen.get(&base) {
        let mut next = existing_count + 1;
        let mut candidate = format!("{base}_{next}");
        while seen.contains_key(&candidate) {
            next += 1;
            candidate = format!("{base}_{next}");
        }
        seen.insert(base, next);
        seen.insert(candidate.clone(), 1);
        candidate
    } else {
        seen.insert(base.clone(), 1);
        base
    }
}

/// Produce unique, non-empty JSON object keys from a CSV header row plus the seen-key map.
pub(super) fn normalize_headers_with_seen(raw: &[String]) -> Result<(Vec<String>, HashMap<String, usize>)> {
    let mut seen: HashMap<String, usize> = HashMap::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for (idx, name) in raw.iter().enumerate() {
        reject_nul_in_value(name, 1)?;
        let base = if name.is_empty() { format!("col_{}", idx + 1) } else { name.clone() };
        out.push(unique_key(base, &mut seen));
    }
    Ok((out, seen))
}

pub(super) fn csv_record_to_jsonb(
    headers: &[String],
    header_seen: &HashMap<String, usize>,
    record: &[String],
    line: usize,
) -> Result<Jsonb> {
    let mut pairs = Vec::with_capacity(headers.len().max(record.len()));
    for (col_idx, key) in headers.iter().enumerate() {
        let val = match record.get(col_idx) {
            Some(s) => { reject_nul_in_value(s, line)?; Jsonb::String(s.clone()) }
            None => Jsonb::Null,
        };
        pairs.push((key.clone(), val));
    }
    if record.len() > headers.len() {
        let mut extra_seen: HashMap<String, usize> = HashMap::new();
        for (col_idx, s) in record.iter().enumerate().skip(headers.len()) {
            reject_nul_in_value(s, line)?;
            let base = format!("col_{}", col_idx + 1);
            let key = if let Some(&existing_count) = extra_seen.get(&base).or_else(|| header_seen.get(&base)) {
                let mut next = existing_count + 1;
                let mut candidate = format!("{base}_{next}");
                while extra_seen.contains_key(&candidate) || header_seen.contains_key(&candidate) {
                    next += 1;
                    candidate = format!("{base}_{next}");
                }
                extra_seen.insert(base, next);
                extra_seen.insert(candidate.clone(), 1);
                candidate
            } else {
                extra_seen.insert(base.clone(), 1);
                base
            };
            pairs.push((key, Jsonb::String(s.clone())));
        }
    }
    Ok(Jsonb::object_from_pairs(pairs))
}

/// Streaming RFC 4180 record splitter handling quoted fields, doubled `""`, embedded
/// commas/newlines, CRLF/LF/CR endings, strict quote placement, and 1-column blank rows.
pub(super) struct CsvStream {
    delimiter: char,
    started: bool,
    row: Vec<String>,
    field: String,
    in_quotes: bool,
    field_quoted: bool,
    row_had_quotes: bool,
    after_closing_quote: bool,
    line: usize,
    quote_start_line: usize,
    header_len: Option<usize>,
}

impl CsvStream {
    pub(super) fn new(delimiter: char) -> Result<Self> {
        check_csv_delimiter(delimiter)?;
        Ok(Self {
            delimiter, started: false, row: Vec::new(), field: String::new(),
            in_quotes: false, field_quoted: false, row_had_quotes: false, after_closing_quote: false,
            line: 1, quote_start_line: 1, header_len: None,
        })
    }

    fn emit(&mut self, mut row: Vec<String>, on_record: &mut impl FnMut(Vec<String>) -> Result<()>) -> Result<()> {
        let is_blank = !self.row_had_quotes && row.len() == 1 && row[0].is_empty();
        // Skip unquoted blank lines before the header or in multi-column CSVs; keep them in 1-col CSVs.
        if is_blank && self.header_len != Some(1) { return Ok(()); }
        if self.header_len.is_none() { self.header_len = Some(row.len()); }
        row.shrink_to_fit();
        on_record(row)
    }

    fn end_row(&mut self, on_record: &mut impl FnMut(Vec<String>) -> Result<()>) -> Result<()> {
        self.row.push(std::mem::take(&mut self.field));
        let row = std::mem::take(&mut self.row);
        self.emit(row, on_record)?;
        self.field_quoted = false;
        self.row_had_quotes = false;
        self.after_closing_quote = false;
        self.line += 1;
        Ok(())
    }

    pub(super) fn feed(&mut self, chunk: &str, on_record: &mut impl FnMut(Vec<String>) -> Result<()>) -> Result<()> {
        let text = if !self.started {
            self.started = true;
            chunk.strip_prefix('\u{feff}').unwrap_or(chunk)
        } else {
            chunk
        };
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if self.in_quotes {
                if ch == '"' {
                    if chars.peek() == Some(&'"') { chars.next(); self.field.push('"'); }
                    else { self.in_quotes = false; self.after_closing_quote = true; }
                } else if ch == '\r' {
                    self.field.push('\r');
                    if chars.peek() == Some(&'\n') { chars.next(); self.field.push('\n'); }
                    self.line += 1;
                } else if ch == '\n' {
                    self.field.push('\n');
                    self.line += 1;
                } else {
                    self.field.push(ch);
                }
                continue;
            }
            if self.after_closing_quote {
                if ch == self.delimiter {
                    self.row.push(std::mem::take(&mut self.field));
                    self.field_quoted = false;
                    self.after_closing_quote = false;
                } else if ch == '\r' {
                    if chars.peek() == Some(&'\n') { chars.next(); }
                    self.end_row(on_record)?;
                } else if ch == '\n' {
                    self.end_row(on_record)?;
                } else {
                    return Err(PgError::new(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        format!("CSV syntax error on line {}: unexpected character '{ch}' after closing quote", self.line),
                    ));
                }
                continue;
            }
            if ch == self.delimiter {
                self.row.push(std::mem::take(&mut self.field));
                self.field_quoted = false;
            } else if ch == '\r' {
                if chars.peek() == Some(&'\n') { chars.next(); }
                self.end_row(on_record)?;
            } else if ch == '\n' {
                self.end_row(on_record)?;
            } else if ch == '"' {
                if self.field.is_empty() && !self.field_quoted {
                    self.in_quotes = true;
                    self.field_quoted = true;
                    self.row_had_quotes = true;
                    self.quote_start_line = self.line;
                } else {
                    return Err(PgError::new(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        format!("CSV syntax error on line {}: unexpected quote inside unquoted field", self.line),
                    ));
                }
            } else {
                self.field.push(ch);
            }
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, on_record: &mut impl FnMut(Vec<String>) -> Result<()>) -> Result<()> {
        if self.in_quotes {
            return Err(PgError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                format!("CSV syntax error on line {}: unterminated quoted field", self.quote_start_line),
            ));
        }
        if !self.row.is_empty() || !self.field.is_empty() || self.row_had_quotes {
            self.row.push(std::mem::take(&mut self.field));
            let row = std::mem::take(&mut self.row);
            self.emit(row, on_record)?;
        }
        Ok(())
    }
}
