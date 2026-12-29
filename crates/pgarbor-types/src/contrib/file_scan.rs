//! Pure-safe-Rust zero-ETL file scanning helpers for PGArbor built-in functions
//! (`pgarbor_read_csv`, `pgarbor_read_jsonl`, `pgarbor_file_schema`, OIDs `9924..=9926`).
//!
//! Zero new dependencies, zero `unsafe`, synchronous, and `wasm32-unknown-unknown` clean
//! (host filesystem reads return `0A000` on `wasm32` while in-memory parsers stay available).

use std::collections::{BTreeMap, HashMap};

use pgarbor_common::{PgError, Result, SqlState};

use crate::json::parse::parse_jsonb;
use crate::json::Jsonb;
use crate::numeric::Numeric;

/// Default maximum host file size read by file-scan functions (64 MiB).
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Parquet header and footer magic bytes.
pub const PARQUET_MAGIC: &[u8; 4] = b"PAR1";

/// Minimum byte length of a valid Parquet file: leading `PAR1` + u32 footer length + trailing `PAR1`.
const MIN_PARQUET_BYTES: usize = 12;

/// Recognized external file formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileFormat {
    Csv,
    Tsv,
    Jsonl,
    Parquet,
    Unknown,
}

impl FileFormat {
    /// Canonical lowercase format name.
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
        if lower.ends_with(".csv") {
            FileFormat::Csv
        } else if lower.ends_with(".tsv") {
            FileFormat::Tsv
        } else if lower.ends_with(".jsonl") || lower.ends_with(".ndjson") {
            FileFormat::Jsonl
        } else if lower.ends_with(".parquet") {
            FileFormat::Parquet
        } else {
            FileFormat::Unknown
        }
    }
}

/// Validate a user-supplied file path before touching the host filesystem.
pub fn validate_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "file path cannot be empty"));
    }
    if path.contains('\0') {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "invalid file path: path must not contain NUL bytes",
        ));
    }
    Ok(())
}

/// Choose delimiter for `pgarbor_read_csv(path)` (tab for `.tsv`, comma otherwise).
pub fn delimiter_for_path(path: &str) -> char {
    if FileFormat::from_path(path) == FileFormat::Tsv {
        '\t'
    } else {
        ','
    }
}

/// Read up to `max_bytes` from a host file using a bounded streaming read.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_file_bytes(path: &str, max_bytes: u64) -> Result<Vec<u8>> {
    use std::io::Read;

    validate_path(path)?;
    let file = std::fs::File::open(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => PgError::new(
            SqlState(*b"58P01"),
            format!("could not open file \"{path}\" for reading: No such file or directory"),
        ),
        std::io::ErrorKind::PermissionDenied => PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("could not open file \"{path}\" for reading: Permission denied"),
        ),
        _ => PgError::new(SqlState(*b"58P01"), format!("could not open file \"{path}\" for reading: {err}")),
    })?;

    let meta = file.metadata().map_err(|err| {
        PgError::new(SqlState(*b"58P01"), format!("could not stat file \"{path}\": {err}"))
    })?;
    if meta.is_dir() {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("could not read file \"{path}\": Is a directory"),
        ));
    }
    if meta.len() > max_bytes {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("file \"{path}\" exceeds maximum allowed size of {max_bytes} bytes"),
        ));
    }

    let initial_cap = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0).min(1024 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    let limit = max_bytes.saturating_add(1);
    file.take(limit).read_to_end(&mut buf).map_err(|err| {
        PgError::new(SqlState(*b"58P01"), format!("could not read file \"{path}\": {err}"))
    })?;
    if (buf.len() as u64) > max_bytes {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("file \"{path}\" exceeds maximum allowed size of {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

/// Host filesystem reads are unavailable on `wasm32-unknown-unknown`.
#[cfg(target_arch = "wasm32")]
pub fn read_file_bytes(path: &str, _max_bytes: u64) -> Result<Vec<u8>> {
    validate_path(path)?;
    Err(PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        "host file reading is not supported on wasm32 targets",
    ))
}

/// Read up to `max_bytes` from a host file as valid UTF-8 text.
pub fn read_file_text(path: &str, max_bytes: u64) -> Result<String> {
    let bytes = read_file_bytes(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| {
        PgError::new(
            SqlState(*b"22021"),
            format!("file \"{path}\" is not valid UTF-8: {err}"),
        )
    })
}

/// Read a CSV/TSV file at `path` into JSONB objects using the default size cap.
pub fn read_csv_file(path: &str) -> Result<Vec<Jsonb>> {
    let text = read_file_text(path, MAX_FILE_BYTES)?;
    parse_csv_rows(&text, delimiter_for_path(path))
}

/// Read a JSONL/NDJSON file at `path` into JSONB values using the default size cap.
pub fn read_jsonl_file(path: &str) -> Result<Vec<Jsonb>> {
    let text = read_file_text(path, MAX_FILE_BYTES)?;
    parse_jsonl_rows(&text)
}

/// Parse RFC 4180 CSV/TSV content into JSONB objects keyed by the header row.
pub fn parse_csv_rows(content: &str, delimiter: char) -> Result<Vec<Jsonb>> {
    let (_headers, rows) = parse_csv_table(content, delimiter)?;
    Ok(rows)
}

/// Parse RFC 4180 CSV/TSV content, returning both normalized header names and row objects.
pub fn parse_csv_table(content: &str, delimiter: char) -> Result<(Vec<String>, Vec<Jsonb>)> {
    if matches!(delimiter, '"' | '\r' | '\n' | '\0') {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "CSV delimiter cannot be a quote, newline, or NUL character",
        ));
    }
    let records = parse_csv_records(content, delimiter)?;
    let Some((raw_header, data_records)) = records.split_first() else {
        return Ok((Vec::new(), Vec::new()));
    };

    let headers = normalize_headers(raw_header)?;
    let mut rows = Vec::with_capacity(data_records.len());
    for (row_idx, record) in data_records.iter().enumerate() {
        let mut pairs = Vec::with_capacity(headers.len().max(record.len()));
        for (col_idx, key) in headers.iter().enumerate() {
            let val = match record.get(col_idx) {
                Some(s) => {
                    reject_nul_in_value(s, row_idx + 2)?;
                    Jsonb::String(s.clone())
                }
                None => Jsonb::Null,
            };
            pairs.push((key.clone(), val));
        }
        if record.len() > headers.len() {
            for (col_idx, s) in record.iter().enumerate().skip(headers.len()) {
                reject_nul_in_value(s, row_idx + 2)?;
                pairs.push((format!("col_{}", col_idx + 1), Jsonb::String(s.clone())));
            }
        }
        rows.push(Jsonb::object_from_pairs(pairs));
    }
    Ok((headers, rows))
}

fn reject_nul_in_value(s: &str, line: usize) -> Result<()> {
    if s.contains('\0') {
        return Err(PgError::new(
            SqlState(*b"22P05"),
            format!("CSV field on line {line} contains unsupported NUL byte"),
        ));
    }
    Ok(())
}

/// Produce unique, non-empty JSON object keys from a CSV header row.
fn normalize_headers(raw: &[String]) -> Result<Vec<String>> {
    let mut seen: HashMap<String, usize> = HashMap::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for (idx, name) in raw.iter().enumerate() {
        reject_nul_in_value(name, 1)?;
        let base = if name.is_empty() {
            format!("col_{}", idx + 1)
        } else {
            name.clone()
        };
        let key = if let Some(&existing_count) = seen.get(&base) {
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
        };
        out.push(key);
    }
    Ok(out)
}

/// RFC 4180 record splitter handling quoted fields, doubled `""`, embedded commas/newlines,
/// CRLF/LF/CR endings, and strict quote placement.
fn parse_csv_records(content: &str, delimiter: char) -> Result<Vec<Vec<String>>> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    if stripped.is_empty() {
        return Ok(Vec::new());
    }

    let mut records: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut field_quoted = false;
    let mut row_had_quotes = false;
    let mut after_closing_quote = false;
    let mut line: usize = 1;
    let mut quote_start_line: usize = 1;

    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                    after_closing_quote = true;
                }
            } else {
                if ch == '\r' {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                        field.push('\r');
                        field.push('\n');
                    } else {
                        field.push('\r');
                    }
                    line += 1;
                } else if ch == '\n' {
                    field.push('\n');
                    line += 1;
                } else {
                    field.push(ch);
                }
            }
            continue;
        }

        if after_closing_quote {
            if ch == delimiter {
                row.push(std::mem::take(&mut field));
                field_quoted = false;
                after_closing_quote = false;
            } else if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                push_record(&mut records, std::mem::take(&mut row), row_had_quotes);
                field_quoted = false;
                row_had_quotes = false;
                after_closing_quote = false;
                line += 1;
            } else if ch == '\n' {
                row.push(std::mem::take(&mut field));
                push_record(&mut records, std::mem::take(&mut row), row_had_quotes);
                field_quoted = false;
                row_had_quotes = false;
                after_closing_quote = false;
                line += 1;
            } else {
                return Err(PgError::new(
                    SqlState::INVALID_TEXT_REPRESENTATION,
                    format!("CSV syntax error on line {line}: unexpected character '{ch}' after closing quote"),
                ));
            }
            continue;
        }

        if ch == delimiter {
            row.push(std::mem::take(&mut field));
            field_quoted = false;
        } else if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut field));
            push_record(&mut records, std::mem::take(&mut row), row_had_quotes);
            field_quoted = false;
            row_had_quotes = false;
            line += 1;
        } else if ch == '\n' {
            row.push(std::mem::take(&mut field));
            push_record(&mut records, std::mem::take(&mut row), row_had_quotes);
            field_quoted = false;
            row_had_quotes = false;
            line += 1;
        } else if ch == '"' {
            if field.is_empty() && !field_quoted {
                in_quotes = true;
                field_quoted = true;
                row_had_quotes = true;
                quote_start_line = line;
            } else {
                return Err(PgError::new(
                    SqlState::INVALID_TEXT_REPRESENTATION,
                    format!("CSV syntax error on line {line}: unexpected quote inside unquoted field"),
                ));
            }
        } else {
            field.push(ch);
        }
    }

    if in_quotes {
        return Err(PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("CSV syntax error on line {quote_start_line}: unterminated quoted field"),
        ));
    }

    if !row.is_empty() || !field.is_empty() || row_had_quotes {
        row.push(field);
        push_record(&mut records, row, row_had_quotes);
    }
    Ok(records)
}

fn push_record(records: &mut Vec<Vec<String>>, row: Vec<String>, had_quotes: bool) {
    // Skip unquoted blank lines (e.g. trailing empty lines in CRLF/LF files).
    if !had_quotes && row.len() == 1 && row[0].is_empty() {
        return;
    }
    records.push(row);
}

/// Parse JSONL/NDJSON content into JSONB values, skipping blank lines.
pub fn parse_jsonl_rows(content: &str) -> Result<Vec<Jsonb>> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut rows = Vec::new();
    for (idx, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value = parse_jsonb(trimmed).map_err(|err| {
            PgError::new(
                err.sqlstate,
                format!("malformed JSON on line {}: {}", idx + 1, err.message),
            )
        })?;
        rows.push(value);
    }
    Ok(rows)
}

/// Validate a Parquet file's leading/trailing `PAR1` magic bytes and footer length bounds.
pub fn inspect_parquet_footer(bytes: &[u8]) -> Result<Jsonb> {
    if bytes.len() < MIN_PARQUET_BYTES {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "invalid Parquet file: expected at least {MIN_PARQUET_BYTES} bytes, got {}",
                bytes.len()
            ),
        ));
    }
    if &bytes[..4] != PARQUET_MAGIC {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "invalid Parquet file: missing leading PAR1 magic bytes",
        ));
    }
    let tail_start = bytes.len() - 4;
    if &bytes[tail_start..] != PARQUET_MAGIC {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "invalid Parquet file: missing trailing PAR1 magic bytes",
        ));
    }
    let len_bytes: [u8; 4] = bytes[tail_start - 4..tail_start]
        .try_into()
        .map_err(|_| PgError::internal("failed to slice Parquet footer length"))?;
    let footer_len = u64::from(u32::from_le_bytes(len_bytes));
    let body_len = (bytes.len() as u64) - (MIN_PARQUET_BYTES as u64);
    if footer_len > body_len {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "invalid Parquet file: footer length {footer_len} exceeds available {body_len} bytes"
            ),
        ));
    }
    let footer_offset = (bytes.len() as u64) - 8 - footer_len;
    let data_bytes = footer_offset - 4;

    Ok(Jsonb::object_from_pairs(vec![
        ("format".to_string(), Jsonb::String("parquet".to_string())),
        ("bytes".to_string(), jsonb_u64(bytes.len() as u64)),
        ("valid_magic".to_string(), Jsonb::Bool(true)),
        ("footer_bytes".to_string(), jsonb_u64(footer_len)),
        ("footer_offset".to_string(), jsonb_u64(footer_offset)),
        ("data_bytes".to_string(), jsonb_u64(data_bytes)),
        ("thrift_decoded".to_string(), Jsonb::Bool(false)),
    ]))
}

/// Inspect a host file's format and schema metadata using the default size cap.
pub fn inspect_file_schema(path: &str) -> Result<Jsonb> {
    inspect_file_schema_with_limit(path, MAX_FILE_BYTES)
}

/// Inspect a host file's format and schema metadata with an explicit byte limit.
pub fn inspect_file_schema_with_limit(path: &str, max_bytes: u64) -> Result<Jsonb> {
    let bytes = read_file_bytes(path, max_bytes)?;
    let mut format = FileFormat::from_path(path);
    if format == FileFormat::Unknown && bytes.len() >= 4 && &bytes[..4] == PARQUET_MAGIC {
        format = FileFormat::Parquet;
    }

    match format {
        FileFormat::Parquet => {
            let meta = inspect_parquet_footer(&bytes)?;
            let mut pairs = match meta {
                Jsonb::Object(p) => p,
                _ => Vec::new(),
            };
            pairs.push(("path".to_string(), Jsonb::String(path.to_string())));
            Ok(Jsonb::object_from_pairs(pairs))
        }
        FileFormat::Csv | FileFormat::Tsv => {
            let text = String::from_utf8(bytes).map_err(|err| {
                PgError::new(
                    SqlState(*b"22021"),
                    format!("file \"{path}\" is not valid UTF-8: {err}"),
                )
            })?;
            let delim = if format == FileFormat::Tsv { '\t' } else { ',' };
            let (headers, rows) = parse_csv_table(&text, delim)?;
            let columns = headers
                .into_iter()
                .map(|name| {
                    Jsonb::object_from_pairs(vec![
                        ("name".to_string(), Jsonb::String(name)),
                        ("type".to_string(), Jsonb::String("text".to_string())),
                    ])
                })
                .collect();
            Ok(Jsonb::object_from_pairs(vec![
                ("path".to_string(), Jsonb::String(path.to_string())),
                ("format".to_string(), Jsonb::String(format.as_str().to_string())),
                ("bytes".to_string(), jsonb_u64(text.len() as u64)),
                ("row_count".to_string(), jsonb_u64(rows.len() as u64)),
                ("columns".to_string(), Jsonb::Array(columns)),
            ]))
        }
        FileFormat::Jsonl => {
            let text = String::from_utf8(bytes).map_err(|err| {
                PgError::new(
                    SqlState(*b"22021"),
                    format!("file \"{path}\" is not valid UTF-8: {err}"),
                )
            })?;
            let rows = parse_jsonl_rows(&text)?;
            let mut col_types: BTreeMap<String, &'static str> = BTreeMap::new();
            for row in &rows {
                if let Jsonb::Object(pairs) = row {
                    for (k, v) in pairs {
                        let t = v.type_name();
                        col_types
                            .entry(k.clone())
                            .and_modify(|existing| {
                                if *existing == "null" {
                                    *existing = t;
                                } else if t != "null" && *existing != t {
                                    *existing = "mixed";
                                }
                            })
                            .or_insert(t);
                    }
                }
            }
            let columns = col_types
                .into_iter()
                .map(|(name, ty)| {
                    Jsonb::object_from_pairs(vec![
                        ("name".to_string(), Jsonb::String(name)),
                        ("type".to_string(), Jsonb::String(ty.to_string())),
                    ])
                })
                .collect();
            Ok(Jsonb::object_from_pairs(vec![
                ("path".to_string(), Jsonb::String(path.to_string())),
                ("format".to_string(), Jsonb::String("jsonl".to_string())),
                ("bytes".to_string(), jsonb_u64(text.len() as u64)),
                ("row_count".to_string(), jsonb_u64(rows.len() as u64)),
                ("columns".to_string(), Jsonb::Array(columns)),
            ]))
        }
        FileFormat::Unknown => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "unsupported file format for \"{path}\": expected .csv, .tsv, .jsonl, .ndjson, or .parquet"
            ),
        )),
    }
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
    fn csv_duplicate_and_empty_headers_and_ragged_rows() {
        let csv = "id,,id,id_2\n10,x\n20,y,z,w,extra\n";
        let (headers, rows) = parse_csv_table(csv, ',').unwrap();
        assert_eq!(headers, vec!["id", "col_2", "id_2", "id_2_2"]);
        assert_eq!(rows[0].get_key("id"), Some(&Jsonb::String("10".into())));
        assert_eq!(rows[0].get_key("col_2"), Some(&Jsonb::String("x".into())));
        assert_eq!(rows[0].get_key("id_2"), Some(&Jsonb::Null));
        assert_eq!(rows[1].get_key("id_2_2"), Some(&Jsonb::String("w".into())));
        assert_eq!(rows[1].get_key("col_5"), Some(&Jsonb::String("extra".into())));
    }

    #[test]
    fn csv_tsv_and_empty_input() {
        assert!(parse_csv_rows("", ',').unwrap().is_empty());
        assert!(parse_csv_rows("a,b\n", ',').unwrap().is_empty());
        let tsv = "k\tv\nalpha\t1\nbeta\t2\n";
        let rows = parse_csv_rows(tsv, '\t').unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].get_key("k"), Some(&Jsonb::String("beta".into())));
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
        assert_eq!(meta.get_key("valid_magic"), Some(&Jsonb::Bool(true)));
        assert_eq!(meta.get_key("footer_bytes"), Some(&jsonb_u64(footer.len() as u64)));
        assert_eq!(meta.get_key("bytes"), Some(&jsonb_u64(buf.len() as u64)));
        assert_eq!(meta.get_key("data_bytes"), Some(&jsonb_u64(b"row-group-payload".len() as u64)));
        assert_eq!(meta.get_key("thrift_decoded"), Some(&Jsonb::Bool(false)));

        // Too short.
        assert_eq!(inspect_parquet_footer(b"PAR1PAR1").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        // Bad leading magic.
        let mut bad_head = buf.clone();
        bad_head[0] = b'X';
        assert!(inspect_parquet_footer(&bad_head).unwrap_err().message.contains("leading PAR1"));
        // Bad trailing magic.
        let mut bad_tail = buf.clone();
        *bad_tail.last_mut().unwrap() = b'X';
        assert!(inspect_parquet_footer(&bad_tail).unwrap_err().message.contains("trailing PAR1"));
        // Out-of-bounds footer length.
        let mut bad_len = buf;
        let len_off = bad_len.len() - 8;
        bad_len[len_off..len_off + 4].copy_from_slice(&999u32.to_le_bytes());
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
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "pgarbor-file-scan-{label}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn size_cap_enforced_and_schema_inferred() {
        let dir = TempDirGuard::new("schema");
        let csv_path = dir.0.join("sample.csv");
        std::fs::write(&csv_path, "id,name\n1,alice\n2,bob\n").unwrap();
        let err = read_file_bytes(csv_path.to_str().unwrap(), 8).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert!(err.message.contains("exceeds maximum allowed size"));

        let schema = inspect_file_schema(csv_path.to_str().unwrap()).unwrap();
        assert_eq!(schema.get_key("format"), Some(&Jsonb::String("csv".into())));
        assert_eq!(schema.get_key("row_count"), Some(&jsonb_u64(2)));

        let jsonl_path = dir.0.join("events.jsonl");
        std::fs::write(&jsonl_path, "{\"id\":1,\"tag\":null}\n{\"id\":2,\"tag\":\"ok\"}\n{\"id\":\"three\"}\n").unwrap();
        let schema = inspect_file_schema(jsonl_path.to_str().unwrap()).unwrap();
        assert_eq!(schema.get_key("format"), Some(&Jsonb::String("jsonl".into())));
        assert_eq!(schema.get_key("row_count"), Some(&jsonb_u64(3)));
        let cols = match schema.get_key("columns") {
            Some(Jsonb::Array(a)) => a,
            _ => panic!("expected columns array"),
        };
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[0].get_key("name"), Some(&Jsonb::String("id".into())));
        assert_eq!(cols[0].get_key("type"), Some(&Jsonb::String("mixed".into())));
        assert_eq!(cols[1].get_key("name"), Some(&Jsonb::String("tag".into())));
        assert_eq!(cols[1].get_key("type"), Some(&Jsonb::String("string".into())));
    }
}
