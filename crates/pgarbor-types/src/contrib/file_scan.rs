//! Pure-safe-Rust zero-ETL file scanning helpers for PGArbor built-in functions
//! (`pgarbor_read_csv`, `pgarbor_read_jsonl`, `pgarbor_file_schema`, OIDs `9924..=9926`).
//!
//! Zero new dependencies, zero `unsafe`, synchronous, and `wasm32-unknown-unknown` clean
//! (host filesystem reads return `0A000` on `wasm32` while in-memory parsers stay available).

#[cfg(not(target_arch = "wasm32"))]
use std::collections::BTreeMap;
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

use pgarbor_common::{PgError, Result, SqlState};

use crate::json::parse::parse_jsonb;
use crate::json::Jsonb;
use crate::numeric::Numeric;

/// Default maximum host file size read by file-scan functions (64 MiB).
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Default maximum rows materialized by `read_csv_file` / `read_jsonl_file`.
pub const MAX_ROWS: usize = 1_000_000;
/// Default maximum materialized JSONB bytes accumulated by `read_csv_file` / `read_jsonl_file`.
#[cfg(not(target_arch = "wasm32"))]
pub const MAX_MATERIALIZED_BYTES: usize = 128 * 1024 * 1024;
/// Parquet header and footer magic bytes.
pub const PARQUET_MAGIC: &[u8; 4] = b"PAR1";
/// Minimum byte length of a valid Parquet file: leading `PAR1` + u32 footer length + trailing `PAR1`.
const MIN_PARQUET_BYTES: usize = 12;

#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly")))]
const O_NONBLOCK: i32 = 0x0004;
#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly")))]
const O_NOFOLLOW: i32 = 0x0100;
#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "linux", target_os = "android"), not(any(target_arch = "mips", target_arch = "mips64", target_arch = "sparc", target_arch = "sparc64"))))]
const O_NONBLOCK: i32 = 0x0800;
#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "linux", target_os = "android"), any(target_arch = "x86", target_arch = "x86_64", target_arch = "s390x", target_arch = "riscv32", target_arch = "riscv64", target_arch = "loongarch64")))]
const O_NOFOLLOW: i32 = 0x20000;
#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "linux", target_os = "android"), any(target_arch = "arm", target_arch = "aarch64")))]
const O_NOFOLLOW: i32 = 0x8000;
#[cfg(all(not(target_arch = "wasm32"), unix, not(any(
    target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly",
    all(any(target_os = "linux", target_os = "android"), not(any(target_arch = "mips", target_arch = "mips64", target_arch = "sparc", target_arch = "sparc64")))
))))]
const O_NONBLOCK: i32 = 0;
#[cfg(all(not(target_arch = "wasm32"), unix, not(any(
    target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly",
    all(any(target_os = "linux", target_os = "android"), any(target_arch = "x86", target_arch = "x86_64", target_arch = "s390x", target_arch = "riscv32", target_arch = "riscv64", target_arch = "loongarch64", target_arch = "arm", target_arch = "aarch64"))
))))]
const O_NOFOLLOW: i32 = 0;

/// Recognized external file formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileFormat { Csv, Tsv, Jsonl, Parquet, Unknown }

impl FileFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            FileFormat::Csv => "csv",
            FileFormat::Tsv => "tsv",
            FileFormat::Jsonl => "jsonl",
            FileFormat::Parquet => "parquet",
            FileFormat::Unknown => "unknown",
        }
    }

    /// Detect format from a file path extension (case-insensitive).
    pub fn from_path(path: &str) -> Self {
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".csv") { FileFormat::Csv }
        else if lower.ends_with(".tsv") { FileFormat::Tsv }
        else if lower.ends_with(".jsonl") || lower.ends_with(".ndjson") { FileFormat::Jsonl }
        else if lower.ends_with(".parquet") { FileFormat::Parquet }
        else { FileFormat::Unknown }
    }
}

/// Validate a user-supplied file path before touching the host filesystem.
pub fn validate_path(path: &str) -> Result<()> {
    if path.is_empty() { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "file path cannot be empty")); }
    if path.contains('\0') { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid file path: path must not contain NUL bytes")); }
    Ok(())
}

/// Choose delimiter for `pgarbor_read_csv(path)` (tab for `.tsv`, comma otherwise).
pub fn delimiter_for_path(path: &str) -> char {
    if FileFormat::from_path(path) == FileFormat::Tsv { '\t' } else { ',' }
}

#[cfg(not(target_arch = "wasm32"))]
fn size_limit_err(path: &str, max_bytes: u64) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("file \"{path}\" exceeds maximum allowed size of {max_bytes} bytes"))
}

#[cfg(not(target_arch = "wasm32"))]
fn row_limit_err(max_rows: usize) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("file exceeds maximum allowed row count of {max_rows}"))
}

#[cfg(not(target_arch = "wasm32"))]
fn materialized_limit_err(max_bytes: usize) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("materialized file data exceeds maximum allowed size of {max_bytes} bytes"))
}

#[cfg(not(target_arch = "wasm32"))]
fn estimate_jsonb_bytes(v: &Jsonb) -> usize {
    match v {
        Jsonb::Null => 8,
        Jsonb::Bool(_) => 8,
        Jsonb::Number(_) => 32,
        Jsonb::String(s) => 24usize.saturating_add(s.len()),
        Jsonb::Array(items) => items.iter().fold(24usize, |acc, item| acc.saturating_add(estimate_jsonb_bytes(item))),
        Jsonb::Object(pairs) => pairs.iter().fold(24usize, |acc, (k, val)| {
            acc.saturating_add(24).saturating_add(k.len()).saturating_add(estimate_jsonb_bytes(val))
        }),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn utf8_err(path: &str, err: std::str::Utf8Error) -> PgError {
    PgError::new(SqlState(*b"22021"), format!("file \"{path}\" is not valid UTF-8: {err}"))
}

#[cfg(not(target_arch = "wasm32"))]
fn open_regular_file(path: &str, max_bytes: u64) -> Result<(std::fs::File, u64)> {
    validate_path(path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(O_NONBLOCK | O_NOFOLLOW);
    }
    let file = opts.open(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => PgError::new(SqlState(*b"58P01"), format!("could not open file \"{path}\" for reading: No such file or directory")),
        std::io::ErrorKind::PermissionDenied => PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("could not open file \"{path}\" for reading: Permission denied")),
        _ => PgError::new(SqlState(*b"58P01"), format!("could not open file \"{path}\" for reading: {err}")),
    })?;
    let meta = file.metadata().map_err(|err| PgError::new(SqlState(*b"58P01"), format!("could not stat file \"{path}\": {err}")))?;
    if meta.is_dir() { return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("could not read file \"{path}\": Is a directory"))); }
    if !meta.is_file() { return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("could not read file \"{path}\": Not a regular file"))); }
    if meta.len() > max_bytes { return Err(size_limit_err(path, max_bytes)); }
    Ok((file, meta.len()))
}

/// Read up to `max_bytes` from a host file using a bounded streaming read.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_file_bytes(path: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let (file, file_len) = open_regular_file(path, max_bytes)?;
    let initial_cap = usize::try_from(file_len.min(max_bytes)).unwrap_or(0).min(1024 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf)
        .map_err(|err| PgError::new(SqlState(*b"58P01"), format!("could not read file \"{path}\": {err}")))?;
    if (buf.len() as u64) > max_bytes {
        return Err(size_limit_err(path, max_bytes));
    }
    Ok(buf)
}

/// Host filesystem reads are unavailable on `wasm32-unknown-unknown`.
#[cfg(target_arch = "wasm32")]
pub fn read_file_bytes(path: &str, _max_bytes: u64) -> Result<Vec<u8>> {
    validate_path(path)?;
    Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "host file reading is not supported on wasm32 targets"))
}

/// Read up to `max_bytes` from a host file as valid UTF-8 text.
pub fn read_file_text(path: &str, max_bytes: u64) -> Result<String> {
    let bytes = read_file_bytes(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| PgError::new(SqlState(*b"22021"), format!("file \"{path}\" is not valid UTF-8: {err}")))
}

#[cfg(not(target_arch = "wasm32"))]
fn read_utf8_chunks(
    path: &str,
    file: std::fs::File,
    max_bytes: u64,
    mut on_chunk: impl FnMut(&str) -> Result<()>,
) -> Result<u64> {
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(max_bytes.saturating_add(1)));
    let mut raw = Vec::with_capacity(4096);
    let mut total: u64 = 0;
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw)
            .map_err(|err| PgError::new(SqlState(*b"58P01"), format!("could not read file \"{path}\": {err}")))?;
        if n == 0 { break; }
        total = total.saturating_add(n as u64);
        if total > max_bytes { return Err(size_limit_err(path, max_bytes)); }
        let s = std::str::from_utf8(&raw).map_err(|err| utf8_err(path, err))?;
        on_chunk(s)?;
    }
    Ok(total)
}

/// Read a CSV/TSV file at `path` into JSONB objects using bounded streaming I/O.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_csv_file(path: &str) -> Result<Vec<Jsonb>> {
    read_csv_file_with_limits(path, MAX_FILE_BYTES, MAX_ROWS)
}

#[cfg(not(target_arch = "wasm32"))]
fn read_csv_file_with_limits(path: &str, max_bytes: u64, max_rows: usize) -> Result<Vec<Jsonb>> {
    let (file, _) = open_regular_file(path, max_bytes)?;
    let mut parser = CsvStream::new(delimiter_for_path(path))?;
    let mut header_info: Option<(Vec<String>, HashMap<String, usize>)> = None;
    let mut rows = Vec::new();
    let mut mat_bytes: usize = 0;
    let mut data_idx: usize = 0;
    let mut emit = |rec: Vec<String>| -> Result<()> {
        if let Some((headers, seen)) = &header_info {
            if rows.len() >= max_rows { return Err(row_limit_err(max_rows)); }
            let row = csv_record_to_jsonb(headers, seen, &rec, data_idx + 2)?;
            mat_bytes = mat_bytes.saturating_add(estimate_jsonb_bytes(&row));
            if mat_bytes > MAX_MATERIALIZED_BYTES { return Err(materialized_limit_err(MAX_MATERIALIZED_BYTES)); }
            rows.push(row);
            data_idx += 1;
        } else {
            let (headers, seen) = normalize_headers_with_seen(&rec)?;
            header_info = Some((headers, seen));
        }
        Ok(())
    };
    read_utf8_chunks(path, file, max_bytes, |chunk| parser.feed(chunk, &mut emit))?;
    parser.finish(&mut emit)?;
    Ok(rows)
}

#[cfg(target_arch = "wasm32")]
pub fn read_csv_file(path: &str) -> Result<Vec<Jsonb>> {
    let text = read_file_text(path, MAX_FILE_BYTES)?;
    parse_csv_rows(&text, delimiter_for_path(path))
}

/// Read a JSONL/NDJSON file at `path` into JSONB values using bounded streaming I/O.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_jsonl_file(path: &str) -> Result<Vec<Jsonb>> {
    read_jsonl_file_with_limits(path, MAX_FILE_BYTES, MAX_ROWS)
}

#[cfg(not(target_arch = "wasm32"))]
fn read_jsonl_file_with_limits(path: &str, max_bytes: u64, max_rows: usize) -> Result<Vec<Jsonb>> {
    let (file, _) = open_regular_file(path, max_bytes)?;
    let mut rows = Vec::new();
    let mut mat_bytes: usize = 0;
    let mut line_no: usize = 0;
    let mut first = true;
    read_utf8_chunks(path, file, max_bytes, |chunk| {
        let s = if first { first = false; chunk.strip_prefix('\u{feff}').unwrap_or(chunk) } else { chunk };
        line_no += 1;
        let trimmed = s.trim();
        if trimmed.is_empty() { return Ok(()); }
        if rows.len() >= max_rows { return Err(row_limit_err(max_rows)); }
        let row = parse_jsonl_line(trimmed, line_no)?;
        mat_bytes = mat_bytes.saturating_add(estimate_jsonb_bytes(&row));
        if mat_bytes > MAX_MATERIALIZED_BYTES { return Err(materialized_limit_err(MAX_MATERIALIZED_BYTES)); }
        rows.push(row);
        Ok(())
    })?;
    Ok(rows)
}

#[cfg(target_arch = "wasm32")]
pub fn read_jsonl_file(path: &str) -> Result<Vec<Jsonb>> {
    let text = read_file_text(path, MAX_FILE_BYTES)?;
    parse_jsonl_rows(&text)
}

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

fn reject_nul_in_value(s: &str, line: usize) -> Result<()> {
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
fn normalize_headers_with_seen(raw: &[String]) -> Result<(Vec<String>, HashMap<String, usize>)> {
    let mut seen: HashMap<String, usize> = HashMap::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for (idx, name) in raw.iter().enumerate() {
        reject_nul_in_value(name, 1)?;
        let base = if name.is_empty() { format!("col_{}", idx + 1) } else { name.clone() };
        out.push(unique_key(base, &mut seen));
    }
    Ok((out, seen))
}

fn csv_record_to_jsonb(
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
struct CsvStream {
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
    fn new(delimiter: char) -> Result<Self> {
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

    fn feed(&mut self, chunk: &str, on_record: &mut impl FnMut(Vec<String>) -> Result<()>) -> Result<()> {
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

    fn finish(&mut self, on_record: &mut impl FnMut(Vec<String>) -> Result<()>) -> Result<()> {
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

fn parse_jsonl_line(trimmed: &str, line_no: usize) -> Result<Jsonb> {
    parse_jsonb(trimmed).map_err(|err| PgError::new(err.sqlstate, format!("malformed JSON on line {line_no}: {}", err.message)))
}

/// Parse JSONL/NDJSON content into JSONB values, skipping blank lines.
pub fn parse_jsonl_rows(content: &str) -> Result<Vec<Jsonb>> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut rows = Vec::new();
    for (idx, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        rows.push(parse_jsonl_line(trimmed, idx + 1)?);
    }
    Ok(rows)
}

fn parquet_meta_from_parts(file_len: u64, head: &[u8; 4], tail8: &[u8; 8]) -> Result<Jsonb> {
    if file_len < MIN_PARQUET_BYTES as u64 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid Parquet file: expected at least {MIN_PARQUET_BYTES} bytes, got {file_len}")));
    }
    if head != PARQUET_MAGIC { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid Parquet file: missing leading PAR1 magic bytes")); }
    if &tail8[4..8] != PARQUET_MAGIC { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid Parquet file: missing trailing PAR1 magic bytes")); }
    let footer_len = u64::from(u32::from_le_bytes([tail8[0], tail8[1], tail8[2], tail8[3]]));
    let body_len = file_len - (MIN_PARQUET_BYTES as u64);
    if footer_len > body_len {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid Parquet file: footer length {footer_len} exceeds available {body_len} bytes")));
    }
    let footer_offset = file_len - 8 - footer_len;
    let data_bytes = footer_offset - 4;
    Ok(Jsonb::object_from_pairs(vec![
        ("format".to_string(), Jsonb::String("parquet".to_string())),
        ("bytes".to_string(), jsonb_u64(file_len)),
        ("valid_magic".to_string(), Jsonb::Bool(true)),
        ("footer_bytes".to_string(), jsonb_u64(footer_len)),
        ("footer_offset".to_string(), jsonb_u64(footer_offset)),
        ("data_bytes".to_string(), jsonb_u64(data_bytes)),
        ("thrift_decoded".to_string(), Jsonb::Bool(false)),
    ]))
}

/// Validate a Parquet file's leading/trailing `PAR1` magic bytes and footer length bounds.
pub fn inspect_parquet_footer(bytes: &[u8]) -> Result<Jsonb> {
    if bytes.len() < MIN_PARQUET_BYTES {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid Parquet file: expected at least {MIN_PARQUET_BYTES} bytes, got {}", bytes.len()),
        ));
    }
    let head: [u8; 4] = bytes[..4].try_into().map_err(|_| PgError::internal("failed to slice Parquet header"))?;
    let tail8: [u8; 8] = bytes[bytes.len() - 8..].try_into().map_err(|_| PgError::internal("failed to slice Parquet trailer"))?;
    parquet_meta_from_parts(bytes.len() as u64, &head, &tail8)
}

#[cfg(not(target_arch = "wasm32"))]
fn inspect_parquet_file(path: &str, file: &mut std::fs::File, file_len: u64) -> Result<Jsonb> {
    if file_len < MIN_PARQUET_BYTES as u64 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid Parquet file: expected at least {MIN_PARQUET_BYTES} bytes, got {file_len}"),
        ));
    }
    let mut head = [0u8; 4];
    file.seek(SeekFrom::Start(0)).and_then(|_| file.read_exact(&mut head))
        .map_err(|err| PgError::new(SqlState(*b"58P01"), format!("could not read file \"{path}\": {err}")))?;
    let mut tail8 = [0u8; 8];
    file.seek(SeekFrom::End(-8)).and_then(|_| file.read_exact(&mut tail8))
        .map_err(|err| PgError::new(SqlState(*b"58P01"), format!("could not read file \"{path}\": {err}")))?;
    parquet_meta_from_parts(file_len, &head, &tail8)
}

/// Inspect a host file's format and schema metadata using the default size cap.
pub fn inspect_file_schema(path: &str) -> Result<Jsonb> {
    inspect_file_schema_with_limit(path, MAX_FILE_BYTES)
}

/// Inspect a host file's format and schema metadata with an explicit byte limit, streaming
/// CSV/JSONL without retaining row objects and seeking Parquet header/footer only.
#[cfg(not(target_arch = "wasm32"))]
pub fn inspect_file_schema_with_limit(path: &str, max_bytes: u64) -> Result<Jsonb> {
    let (mut file, file_len) = open_regular_file(path, max_bytes)?;
    let mut format = FileFormat::from_path(path);
    if format == FileFormat::Unknown && file_len >= 4 {
        let mut magic = [0u8; 4];
        if file.read_exact(&mut magic).is_ok() && &magic == PARQUET_MAGIC {
            format = FileFormat::Parquet;
        }
        let _ = file.seek(SeekFrom::Start(0));
    }
    match format {
        FileFormat::Parquet => {
            let meta = inspect_parquet_file(path, &mut file, file_len)?;
            let mut pairs = match meta { Jsonb::Object(p) => p, _ => Vec::new() };
            pairs.push(("path".to_string(), Jsonb::String(path.to_string())));
            Ok(Jsonb::object_from_pairs(pairs))
        }
        FileFormat::Csv | FileFormat::Tsv => {
            let delim = if format == FileFormat::Tsv { '\t' } else { ',' };
            let mut parser = CsvStream::new(delim)?;
            let mut headers: Option<Vec<String>> = None;
            let mut row_count: u64 = 0;
            let mut emit = |rec: Vec<String>| -> Result<()> {
                if headers.is_some() {
                    for s in &rec { reject_nul_in_value(s, (row_count as usize) + 2)?; }
                    row_count += 1;
                } else {
                    headers = Some(normalize_headers_with_seen(&rec)?.0);
                }
                Ok(())
            };
            let total = read_utf8_chunks(path, file, max_bytes, |chunk| parser.feed(chunk, &mut emit))?;
            parser.finish(&mut emit)?;
            let columns = headers.unwrap_or_default().into_iter()
                .map(|name| Jsonb::object_from_pairs(vec![
                    ("name".to_string(), Jsonb::String(name)),
                    ("type".to_string(), Jsonb::String("text".to_string())),
                ])).collect();
            Ok(Jsonb::object_from_pairs(vec![
                ("path".to_string(), Jsonb::String(path.to_string())),
                ("format".to_string(), Jsonb::String(format.as_str().to_string())),
                ("bytes".to_string(), jsonb_u64(total)),
                ("row_count".to_string(), jsonb_u64(row_count)),
                ("columns".to_string(), Jsonb::Array(columns)),
            ]))
        }
        FileFormat::Jsonl => {
            let mut col_types: BTreeMap<String, &'static str> = BTreeMap::new();
            let mut row_count: u64 = 0;
            let mut line_no: usize = 0;
            let mut first = true;
            let total = read_utf8_chunks(path, file, max_bytes, |chunk| {
                let s = if first { first = false; chunk.strip_prefix('\u{feff}').unwrap_or(chunk) } else { chunk };
                line_no += 1;
                let trimmed = s.trim();
                if trimmed.is_empty() { return Ok(()); }
                let row = parse_jsonl_line(trimmed, line_no)?;
                row_count += 1;
                if let Jsonb::Object(pairs) = row {
                    for (k, v) in pairs {
                        let t = v.type_name();
                        col_types.entry(k).and_modify(|existing| {
                            if *existing == "null" { *existing = t; }
                            else if t != "null" && *existing != t { *existing = "mixed"; }
                        }).or_insert(t);
                    }
                }
                Ok(())
            })?;
            let columns = col_types.into_iter()
                .map(|(name, ty)| Jsonb::object_from_pairs(vec![
                    ("name".to_string(), Jsonb::String(name)),
                    ("type".to_string(), Jsonb::String(ty.to_string())),
                ])).collect();
            Ok(Jsonb::object_from_pairs(vec![
                ("path".to_string(), Jsonb::String(path.to_string())),
                ("format".to_string(), Jsonb::String("jsonl".to_string())),
                ("bytes".to_string(), jsonb_u64(total)),
                ("row_count".to_string(), jsonb_u64(row_count)),
                ("columns".to_string(), Jsonb::Array(columns)),
            ]))
        }
        FileFormat::Unknown => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unsupported file format for \"{path}\": expected .csv, .tsv, .jsonl, .ndjson, or .parquet"),
        )),
    }
}

#[cfg(target_arch = "wasm32")]
pub fn inspect_file_schema_with_limit(path: &str, _max_bytes: u64) -> Result<Jsonb> {
    validate_path(path)?;
    Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "host file reading is not supported on wasm32 targets"))
}

fn jsonb_u64(n: u64) -> Jsonb {
    Jsonb::Number(Numeric::from_i128(i128::from(n)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_quoted_fields_doubled_quotes_crlf_and_embedded_newlines() {
        let csv = "\u{feff}id,name,note\r\n1,\"Alice, A.\",\"line1\r\nline2\"\r\n2,\"Bob \"\"B\"\"\",plain\n\n";
        let rows = parse_csv_rows(csv, ',').unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get_key("id"), Some(&Jsonb::String("1".into())));
        assert_eq!(rows[0].get_key("name"), Some(&Jsonb::String("Alice, A.".into())));
        assert_eq!(rows[0].get_key("note"), Some(&Jsonb::String("line1\r\nline2".into())));
        assert_eq!(rows[1].get_key("name"), Some(&Jsonb::String("Bob \"B\"".into())));
        assert_eq!(rows[1].get_key("note"), Some(&Jsonb::String("plain".into())));
    }

    #[test]
    fn csv_duplicate_and_empty_headers_and_ragged_rows_no_overwrite() {
        let csv = "id,,id,id_2\n10,x\n20,y,z,w,extra\n";
        let (headers, rows) = parse_csv_table(csv, ',').unwrap();
        assert_eq!(headers, vec!["id", "col_2", "id_2", "id_2_2"]);
        assert_eq!(rows[0].get_key("id"), Some(&Jsonb::String("10".into())));
        assert_eq!(rows[0].get_key("col_2"), Some(&Jsonb::String("x".into())));
        assert_eq!(rows[0].get_key("id_2"), Some(&Jsonb::Null));
        assert_eq!(rows[1].get_key("id_2_2"), Some(&Jsonb::String("w".into())));
        assert_eq!(rows[1].get_key("col_5"), Some(&Jsonb::String("extra".into())));

        let collide = parse_csv_rows("col_3,a\nfirst,second,third\n", ',').unwrap();
        assert_eq!(collide[0].get_key("col_3"), Some(&Jsonb::String("first".into())));
        assert_eq!(collide[0].get_key("a"), Some(&Jsonb::String("second".into())));
        assert_eq!(collide[0].get_key("col_3_2"), Some(&Jsonb::String("third".into())));
    }

    #[test]
    fn csv_one_col_blank_row_preserved_and_tsv_empty() {
        assert!(parse_csv_rows("", ',').unwrap().is_empty());
        assert!(parse_csv_rows("a,b\n", ',').unwrap().is_empty());
        let single = parse_csv_rows("name\nalice\n\nbob\n", ',').unwrap();
        assert_eq!(single.len(), 3);
        assert_eq!(single[0].get_key("name"), Some(&Jsonb::String("alice".into())));
        assert_eq!(single[1].get_key("name"), Some(&Jsonb::String("".into())));
        assert_eq!(single[2].get_key("name"), Some(&Jsonb::String("bob".into())));
        let rows = parse_csv_rows("k\tv\nalpha\t1\nbeta\t2\n", '\t').unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].get_key("v"), Some(&Jsonb::String("2".into())));
    }

    #[test]
    fn csv_rejects_malformed_quotes_and_bad_delimiter() {
        assert_eq!(parse_csv_rows("a,b\n1,\"unclosed", ',').unwrap_err().sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(parse_csv_rows("a,b\n1,\"x\"y", ',').unwrap_err().sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(parse_csv_rows("a,b\n1,x\"y", ',').unwrap_err().sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(parse_csv_rows("a", '"').unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(parse_csv_rows("a\n\0", ',').unwrap_err().sqlstate, SqlState(*b"22P05"));
    }

    #[test]
    fn jsonl_skips_blank_lines_and_reports_line_number() {
        let input = "\n  {\"id\": 1, \"ok\": true}\n   \n{\"id\": 2, \"name\": \"x\"}\r\n\n";
        let rows = parse_jsonl_rows(input).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get_key("ok"), Some(&Jsonb::Bool(true)));
        assert_eq!(rows[1].get_key("name"), Some(&Jsonb::String("x".into())));
        let err = parse_jsonl_rows("{\"ok\":1}\n\n{bad}\n").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        assert!(err.message.contains("line 3"), "unexpected error: {}", err.message);
    }

    #[test]
    fn parquet_footer_validation_and_bounds() {
        let footer = b"thrift-meta";
        let mut buf = Vec::new();
        buf.extend_from_slice(PARQUET_MAGIC);
        buf.extend_from_slice(b"row-group-payload");
        buf.extend_from_slice(footer);
        buf.extend_from_slice(&(footer.len() as u32).to_le_bytes());
        buf.extend_from_slice(PARQUET_MAGIC);
        let meta = inspect_parquet_footer(&buf).unwrap();
        assert_eq!(meta.get_key("format"), Some(&Jsonb::String("parquet".into())));
        assert_eq!(meta.get_key("footer_bytes"), Some(&jsonb_u64(footer.len() as u64)));
        assert_eq!(meta.get_key("data_bytes"), Some(&jsonb_u64(b"row-group-payload".len() as u64)));
        assert_eq!(inspect_parquet_footer(b"PAR1PAR1").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        let mut bad_head = buf.clone(); bad_head[0] = b'X';
        assert!(inspect_parquet_footer(&bad_head).unwrap_err().message.contains("leading PAR1"));
        let mut bad_tail = buf.clone(); *bad_tail.last_mut().unwrap() = b'X';
        assert!(inspect_parquet_footer(&bad_tail).unwrap_err().message.contains("trailing PAR1"));
        let mut bad_len = buf; let off = bad_len.len() - 8;
        bad_len[off..off + 4].copy_from_slice(&999u32.to_le_bytes());
        assert!(inspect_parquet_footer(&bad_len).unwrap_err().message.contains("exceeds available"));
    }

    #[test]
    fn path_validation_rejects_empty_and_nul() {
        assert_eq!(validate_path("").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(validate_path("/tmp/a\0b.csv").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert!(validate_path("/tmp/data.csv").is_ok());
    }

    #[cfg(not(target_arch = "wasm32"))]
    struct TempDirGuard(std::path::PathBuf);
    #[cfg(not(target_arch = "wasm32"))]
    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!("pgarbor-file-scan-{label}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    impl Drop for TempDirGuard { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn size_row_caps_nonregular_rejection_and_streaming_schema() {
        let dir = TempDirGuard::new("schema");
        let csv_path = dir.0.join("sample.csv");
        std::fs::write(&csv_path, "id,name\n1,alice\n2,bob\n3,carol\n").unwrap();
        assert_eq!(read_file_bytes(csv_path.to_str().unwrap(), 8).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(read_csv_file_with_limits(csv_path.to_str().unwrap(), MAX_FILE_BYTES, 2).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        let schema = inspect_file_schema(csv_path.to_str().unwrap()).unwrap();
        assert_eq!(schema.get_key("format"), Some(&Jsonb::String("csv".into())));
        assert_eq!(schema.get_key("row_count"), Some(&jsonb_u64(3)));

        let jsonl_path = dir.0.join("events.jsonl");
        std::fs::write(&jsonl_path, "{\"id\":1,\"tag\":null}\n{\"id\":2,\"tag\":\"ok\"}\n{\"id\":\"three\"}\n").unwrap();
        assert_eq!(read_jsonl_file_with_limits(jsonl_path.to_str().unwrap(), MAX_FILE_BYTES, 2).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        let schema = inspect_file_schema(jsonl_path.to_str().unwrap()).unwrap();
        assert_eq!(schema.get_key("row_count"), Some(&jsonb_u64(3)));
        let cols = match schema.get_key("columns") { Some(Jsonb::Array(a)) => a, _ => panic!("expected columns") };
        assert_eq!(cols[0].get_key("type"), Some(&Jsonb::String("mixed".into())));
        assert_eq!(cols[1].get_key("type"), Some(&Jsonb::String("string".into())));

        let pq_path = dir.0.join("data.bin");
        let mut pq = Vec::new();
        pq.extend_from_slice(PARQUET_MAGIC); pq.extend_from_slice(b"payload-bytes"); pq.extend_from_slice(b"ftr");
        pq.extend_from_slice(&3u32.to_le_bytes()); pq.extend_from_slice(PARQUET_MAGIC);
        std::fs::write(&pq_path, &pq).unwrap();
        let pq_meta = inspect_file_schema(pq_path.to_str().unwrap()).unwrap();
        assert_eq!(pq_meta.get_key("format"), Some(&Jsonb::String("parquet".into())));
        assert_eq!(pq_meta.get_key("footer_bytes"), Some(&jsonb_u64(3)));

        #[cfg(unix)]
        {
            assert_eq!(read_file_bytes("/dev/null", MAX_FILE_BYTES).unwrap_err().sqlstate, SqlState::WRONG_OBJECT_TYPE);
            assert_eq!(read_file_bytes(dir.0.to_str().unwrap(), MAX_FILE_BYTES).unwrap_err().sqlstate, SqlState::WRONG_OBJECT_TYPE);
            let fifo = dir.0.join("pipe.csv");
            if std::process::Command::new("mkfifo").arg(&fifo).status().is_ok_and(|s| s.success()) {
                assert_eq!(read_file_bytes(fifo.to_str().unwrap(), MAX_FILE_BYTES).unwrap_err().sqlstate, SqlState::WRONG_OBJECT_TYPE);
            }
            let sym = dir.0.join("link.csv");
            if std::os::unix::fs::symlink(&csv_path, &sym).is_ok() {
                assert_eq!(read_file_bytes(sym.to_str().unwrap(), MAX_FILE_BYTES).unwrap_err().sqlstate, SqlState(*b"58P01"));
            }
        }
    }
}
