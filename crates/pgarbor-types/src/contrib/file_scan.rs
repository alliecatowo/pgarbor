//! Pure-safe-Rust zero-ETL file scanning helpers for PGArbor built-in functions
//! (`pgarbor_read_csv`, `pgarbor_read_jsonl`, `pgarbor_file_schema`, OIDs `9924..=9926`).
//!
//! Zero new dependencies, zero `unsafe`, synchronous, and `wasm32-unknown-unknown` clean
//! (host filesystem reads return `0A000` on `wasm32` while in-memory parsers stay available).

#[cfg(not(target_arch = "wasm32"))]
use std::collections::{BTreeMap, HashMap};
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
#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "linux", target_os = "android"), any(target_arch = "mips", target_arch = "mips64")))]
const O_NONBLOCK: i32 = 0x0080;
#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "linux", target_os = "android"), any(target_arch = "sparc", target_arch = "sparc64")))]
const O_NONBLOCK: i32 = 0x4000;
#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "linux", target_os = "android"), not(any(target_arch = "mips", target_arch = "mips64", target_arch = "sparc", target_arch = "sparc64"))))]
const O_NONBLOCK: i32 = 0x0800;
#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "linux", target_os = "android"), any(target_arch = "x86", target_arch = "x86_64", target_arch = "s390x", target_arch = "riscv32", target_arch = "riscv64", target_arch = "loongarch64", target_arch = "mips", target_arch = "mips64", target_arch = "sparc", target_arch = "sparc64", target_arch = "csky", target_arch = "hexagon")))]
const O_NOFOLLOW: i32 = 0x20000;
#[cfg(all(not(target_arch = "wasm32"), unix, any(target_os = "linux", target_os = "android"), any(target_arch = "arm", target_arch = "aarch64", target_arch = "powerpc", target_arch = "powerpc64", target_arch = "m68k")))]
const O_NOFOLLOW: i32 = 0x8000;
#[cfg(all(not(target_arch = "wasm32"), unix, not(any(
    target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly",
    target_os = "linux", target_os = "android"
))))]
const O_NONBLOCK: i32 = 0;
#[cfg(all(not(target_arch = "wasm32"), unix, not(any(
    target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly",
    all(any(target_os = "linux", target_os = "android"), any(
        target_arch = "x86", target_arch = "x86_64", target_arch = "s390x",
        target_arch = "riscv32", target_arch = "riscv64", target_arch = "loongarch64",
        target_arch = "mips", target_arch = "mips64", target_arch = "sparc", target_arch = "sparc64",
        target_arch = "csky", target_arch = "hexagon",
        target_arch = "arm", target_arch = "aarch64",
        target_arch = "powerpc", target_arch = "powerpc64", target_arch = "m68k"
    ))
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
        let Some(ext) = std::path::Path::new(path).extension() else {
            return FileFormat::Unknown;
        };
        if ext.eq_ignore_ascii_case("csv") { FileFormat::Csv }
        else if ext.eq_ignore_ascii_case("tsv") { FileFormat::Tsv }
        else if ext.eq_ignore_ascii_case("jsonl") || ext.eq_ignore_ascii_case("ndjson") { FileFormat::Jsonl }
        else if ext.eq_ignore_ascii_case("parquet") { FileFormat::Parquet }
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
    let slot = std::mem::size_of::<Jsonb>();
    match v {
        Jsonb::Null | Jsonb::Bool(_) => slot,
        Jsonb::Number(n) => {
            let extra = match n {
                Numeric::Finite(d) => {
                    let (unscaled, _) = d.as_bigint_and_scale();
                    usize::try_from(unscaled.bits())
                        .unwrap_or(usize::MAX)
                        .div_ceil(8)
                        .saturating_add(std::mem::size_of::<Vec<u8>>())
                }
                _ => 0,
            };
            slot.saturating_add(extra)
        }
        Jsonb::String(s) => slot.saturating_add(s.len()),
        Jsonb::Array(items) => items
            .iter()
            .fold(slot, |acc, item| acc.saturating_add(estimate_jsonb_bytes(item))),
        Jsonb::Object(pairs) => pairs.iter().fold(slot, |acc, (k, val)| {
            acc.saturating_add(std::mem::size_of::<String>())
                .saturating_add(k.len())
                .saturating_add(estimate_jsonb_bytes(val))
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

#[path = "file_scan_csv.rs"]
mod file_scan_csv;
pub use file_scan_csv::{parse_csv_rows, parse_csv_table};
#[cfg(not(target_arch = "wasm32"))]
use file_scan_csv::{csv_record_to_jsonb, normalize_headers_with_seen, reject_nul_in_value, CsvStream};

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
#[path = "file_scan_tests.rs"]
mod tests;
