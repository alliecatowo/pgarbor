//! PostgreSQL `pg_basebackup`-compatible tar + `backup_manifest` v2 bridge (`#196`).
//!
//! Exports a single-file PGArbor `.pga` container into a POSIX ustar tar archive
//! containing `pgarbor_data.pga`, `PG_VERSION` (`"18\n"`), `backup_label`, and
//! `backup_manifest` (PostgreSQL Backup Manifest v2 JSON with SHA-256 member
//! checksums and trailing `Manifest-Checksum`). Zero extra dependencies.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use pgarbor_common::{PgError, Result, SqlState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error;

const TAR_BLOCK: usize = 512;
const MAX_USTAR_NAME: usize = 100;
const MAX_USTAR_PREFIX: usize = 155;
const MAX_USTAR_SIZE: u64 = 0o777_7777_7777; // 8 GiB - 1
const MAX_METADATA_MEMBER: u64 = 16 * 1024 * 1024;
const MANIFEST_VERSION: u32 = 2;
const CHECKSUM_ALGO_SHA256: &str = "SHA256";
const PG_MAJOR_VERSION: &str = "18";
const MEMBER_DATA: &str = "pgarbor_data.pga";
const MEMBER_PG_VERSION: &str = "PG_VERSION";
const MEMBER_BACKUP_LABEL: &str = "backup_label";
const MEMBER_BACKUP_MANIFEST: &str = "backup_manifest";
const WAL_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;

/// Entry in PostgreSQL Backup Manifest v2 `Files` array.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeManifestFile {
    #[serde(rename = "Path")]
    pub path: String,
    #[serde(rename = "Size")]
    pub size: u64,
    #[serde(rename = "Last-Modified")]
    pub last_modified: String,
    #[serde(rename = "Checksum-Algorithm")]
    pub checksum_algorithm: String,
    #[serde(rename = "Checksum")]
    pub checksum: String,
}

/// Entry in PostgreSQL Backup Manifest v2 `WAL-Ranges` array.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeWalRange {
    #[serde(rename = "Timeline")]
    pub timeline: u32,
    #[serde(rename = "Start-LSN")]
    pub start_lsn: String,
    #[serde(rename = "End-LSN")]
    pub end_lsn: String,
}

/// Parsed/exported PostgreSQL Backup Manifest v2 metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeManifest {
    pub version: u32,
    pub files: Vec<BridgeManifestFile>,
    pub wal_ranges: Vec<BridgeWalRange>,
    pub manifest_checksum: String,
}

/// Result of verifying a bridge tar archive via [`verify_pg_backup_tar`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeVerifyReport {
    pub manifest_version: u32,
    pub manifest_checksum_ok: bool,
    pub members_verified: usize,
    pub total_bytes_verified: u64,
    pub pg_version: String,
    pub lsn: String,
    pub timeline: u32,
    pub files: Vec<String>,
}

/// Export `pga_path` into a `pg_basebackup`-compatible POSIX ustar tar archive at `out_tar_path`.
pub fn export_pg_backup_tar(pga_path: &Path, out_tar_path: &Path, lsn: u64, timeline: u32) -> Result<BridgeManifest> {
    let pga_file = File::open(pga_path).map_err(|e| error::open_failed(pga_path, &e))?;
    let pga_size = pga_file.metadata().map_err(|e| error::read_failed(pga_path, &e))?.len();
    if pga_size > MAX_USTAR_SIZE {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("database file \"{}\" ({pga_size} bytes) exceeds POSIX ustar size limit", pga_path.display()),
        ));
    }
    let now_secs = current_unix_secs();
    let last_modified = format_pg_timestamp(now_secs, "GMT");
    let start_time = format_pg_timestamp(now_secs, "UTC");
    let (lsn_str, wal_file) = (format_lsn(lsn), format_wal_filename(timeline, lsn));
    let pg_version_bytes = format!("{PG_MAJOR_VERSION}\n").into_bytes();
    let backup_label_bytes = format!(
        "START WAL LOCATION: {lsn_str} (file {wal_file})\n\
         CHECKPOINT LOCATION: {lsn_str}\n\
         BACKUP METHOD: streamed\n\
         BACKUP FROM: primary\n\
         START TIME: {start_time}\n\
         LABEL: pgarbor pg_bridge backup\n\
         START TIMELINE: {timeline}\n"
    ).into_bytes();

    let out_file = File::create(out_tar_path).map_err(|e| error::open_failed(out_tar_path, &e))?;
    let mut tar = TarWriter { out: BufWriter::new(out_file), mtime: now_secs };
    let pga_hash = tar.write_reader(MEMBER_DATA, BufReader::new(pga_file), pga_size, out_tar_path)?;
    let pg_ver_hash = tar.write_bytes(MEMBER_PG_VERSION, &pg_version_bytes, out_tar_path)?;
    let label_hash = tar.write_bytes(MEMBER_BACKUP_LABEL, &backup_label_bytes, out_tar_path)?;

    let mk = |path: &str, size: u64, checksum: String| BridgeManifestFile {
        path: path.to_string(),
        size,
        last_modified: last_modified.clone(),
        checksum_algorithm: CHECKSUM_ALGO_SHA256.to_string(),
        checksum,
    };
    let files = vec![
        mk(MEMBER_DATA, pga_size, pga_hash),
        mk(MEMBER_PG_VERSION, pg_version_bytes.len() as u64, pg_ver_hash),
        mk(MEMBER_BACKUP_LABEL, backup_label_bytes.len() as u64, label_hash),
    ];
    let wal_ranges = vec![BridgeWalRange { timeline, start_lsn: lsn_str.clone(), end_lsn: lsn_str }];
    let (manifest_bytes, manifest_checksum) = encode_backup_manifest_v2(&files, &wal_ranges)?;
    tar.write_bytes(MEMBER_BACKUP_MANIFEST, &manifest_bytes, out_tar_path)?;
    tar.finish(out_tar_path)?;

    Ok(BridgeManifest { version: MANIFEST_VERSION, files, wal_ranges, manifest_checksum })
}

/// Parse a `pg_bridge` tar archive and verify every member's SHA-256 and `Manifest-Checksum`.
pub fn verify_pg_backup_tar(tar_path: &Path) -> Result<BridgeVerifyReport> {
    let file = File::open(tar_path).map_err(|e| error::open_failed(tar_path, &e))?;
    let mut reader = BufReader::new(file);
    let mut member_hashes: BTreeMap<String, (u64, String)> = BTreeMap::new();
    let (mut pg_ver_raw, mut label_raw, mut manifest_raw) = (None, None, None);
    let mut header = [0u8; TAR_BLOCK];
    let mut saw_eof_blocks = false;

    while read_header_or_eof(&mut reader, &mut header, tar_path)? {
        if header.iter().all(|&b| b == 0) {
            let mut second = [0u8; TAR_BLOCK];
            let got = read_exact_or_eof(&mut reader, &mut second, tar_path)?;
            if got != TAR_BLOCK || !second.iter().all(|&b| b == 0) {
                return Err(error::corrupt("tar archive missing second trailing zero block"));
            }
            saw_eof_blocks = true;
            break;
        }
        let (name, size) = parse_ustar_header(&header)?;
        if member_hashes.contains_key(&name) {
            return Err(error::corrupt(format!("duplicate tar member \"{name}\"")));
        }
        let capture = matches!(name.as_str(), MEMBER_PG_VERSION | MEMBER_BACKUP_LABEL | MEMBER_BACKUP_MANIFEST);
        if capture && size > MAX_METADATA_MEMBER {
            return Err(error::corrupt(format!("tar metadata member \"{name}\" exceeds limit ({size} bytes)")));
        }
        let (mut hasher, mut captured, mut remaining, mut buf) =
            (Sha256::new(), if capture { Vec::with_capacity(size as usize) } else { Vec::new() }, size, [0u8; 32 * 1024]);
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            reader.read_exact(&mut buf[..want]).map_err(|e| error::read_failed(tar_path, &e))?;
            hasher.update(&buf[..want]);
            if capture { captured.extend_from_slice(&buf[..want]); }
            remaining -= want as u64;
        }
        let pad = (TAR_BLOCK - ((size as usize) % TAR_BLOCK)) % TAR_BLOCK;
        if pad > 0 {
            let mut pad_buf = [0u8; TAR_BLOCK];
            reader.read_exact(&mut pad_buf[..pad]).map_err(|e| error::read_failed(tar_path, &e))?;
            if pad_buf[..pad].iter().any(|&b| b != 0) {
                return Err(error::corrupt(format!("non-zero tar padding after member \"{name}\"")));
            }
        }
        member_hashes.insert(name.clone(), (size, hex_lower(&hasher.finalize())));
        match name.as_str() {
            MEMBER_PG_VERSION => pg_ver_raw = Some(captured),
            MEMBER_BACKUP_LABEL => label_raw = Some(captured),
            MEMBER_BACKUP_MANIFEST => manifest_raw = Some(captured),
            _ => {}
        }
    }
    if !saw_eof_blocks {
        return Err(error::corrupt("tar archive truncated before trailing zero blocks"));
    }
    let manifest_bytes = manifest_raw.ok_or_else(|| error::corrupt("tar archive missing \"backup_manifest\""))?;
    let pg_ver_bytes = pg_ver_raw.ok_or_else(|| error::corrupt("tar archive missing \"PG_VERSION\""))?;
    let label_bytes = label_raw.ok_or_else(|| error::corrupt("tar archive missing \"backup_label\""))?;
    if !member_hashes.contains_key(MEMBER_DATA) {
        return Err(error::corrupt("tar archive missing \"pgarbor_data.pga\""));
    }

    let manifest = verify_and_parse_manifest(&manifest_bytes)?;
    let label_text = std::str::from_utf8(&label_bytes).map_err(|_| error::corrupt("backup_label is not valid UTF-8"))?;
    for req in ["START WAL LOCATION:", "CHECKPOINT LOCATION:", "START TIME:", "LABEL:"] {
        if !label_text.contains(req) {
            return Err(error::corrupt(format!("backup_label missing \"{req}\"")));
        }
    }
    let (mut manifest_paths, mut total_bytes_verified) = (BTreeMap::new(), 0u64);
    for entry in &manifest.files {
        if entry.checksum_algorithm != CHECKSUM_ALGO_SHA256 {
            return Err(error::corrupt(format!("unsupported checksum algorithm \"{}\" for \"{}\"", entry.checksum_algorithm, entry.path)));
        }
        let (actual_size, actual_hash) = member_hashes.get(&entry.path)
            .ok_or_else(|| error::corrupt(format!("manifest file \"{}\" missing from tar", entry.path)))?;
        if *actual_size != entry.size {
            return Err(error::corrupt(format!("size mismatch for \"{}\": manifest {}, tar {}", entry.path, entry.size, actual_size)));
        }
        if !actual_hash.eq_ignore_ascii_case(&entry.checksum) {
            return Err(error::corrupt(format!("SHA-256 mismatch for \"{}\": manifest {}, tar {}", entry.path, entry.checksum, actual_hash)));
        }
        total_bytes_verified = total_bytes_verified.saturating_add(*actual_size);
        manifest_paths.insert(entry.path.clone(), ());
    }
    for name in member_hashes.keys() {
        if name != MEMBER_BACKUP_MANIFEST && !manifest_paths.contains_key(name) {
            return Err(error::corrupt(format!("tar member \"{name}\" is not listed in backup_manifest")));
        }
    }

    let pg_version = std::str::from_utf8(&pg_ver_bytes)
        .map_err(|_| error::corrupt("PG_VERSION is not valid UTF-8"))?.trim().to_string();
    let (lsn, timeline) = manifest.wal_ranges.first()
        .map(|w| (w.start_lsn.clone(), w.timeline)).unwrap_or_else(|| ("0/0".into(), 1));
    Ok(BridgeVerifyReport {
        manifest_version: manifest.version,
        manifest_checksum_ok: true,
        members_verified: manifest.files.len(),
        total_bytes_verified,
        pg_version,
        lsn,
        timeline,
        files: manifest.files.iter().map(|f| f.path.clone()).collect(),
    })
}

fn encode_backup_manifest_v2(files: &[BridgeManifestFile], wal_ranges: &[BridgeWalRange]) -> Result<(Vec<u8>, String)> {
    let files_json = serde_json::to_string(files)
        .map_err(|e| PgError::internal(format!("failed to encode backup_manifest Files: {e}")))?;
    let wal_json = serde_json::to_string(wal_ranges)
        .map_err(|e| PgError::internal(format!("failed to encode backup_manifest WAL-Ranges: {e}")))?;
    let mut full = format!(
        "{{ \"PostgreSQL-Backup-Manifest-Version\": {MANIFEST_VERSION},\n\"Files\": {files_json},\n\"WAL-Ranges\": {wal_json},\n"
    );
    let checksum = hex_lower(&Sha256::digest(full.as_bytes()));
    full.push_str(&format!("\"Manifest-Checksum\": \"{checksum}\" }}\n"));
    Ok((full.into_bytes(), checksum))
}

fn verify_and_parse_manifest(raw: &[u8]) -> Result<BridgeManifest> {
    let text = std::str::from_utf8(raw).map_err(|_| error::corrupt("backup_manifest is not valid UTF-8"))?;
    let marker_pos = text.rfind("\"Manifest-Checksum\"")
        .ok_or_else(|| error::corrupt("backup_manifest missing \"Manifest-Checksum\""))?;
    let expected_digest = hex_lower(&Sha256::digest(&raw[..marker_pos]));
    let val: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|e| error::corrupt(format!("invalid backup_manifest JSON: {e}")))?;
    let obj = val.as_object().ok_or_else(|| error::corrupt("backup_manifest root must be a JSON object"))?;
    let version_u64 = obj.get("PostgreSQL-Backup-Manifest-Version").and_then(serde_json::Value::as_u64)
        .ok_or_else(|| error::corrupt("backup_manifest missing version"))?;
    if version_u64 != u64::from(MANIFEST_VERSION) {
        return Err(error::corrupt(format!("unsupported PostgreSQL-Backup-Manifest-Version {version_u64}")));
    }
    let stored_checksum = obj.get("Manifest-Checksum").and_then(serde_json::Value::as_str)
        .ok_or_else(|| error::corrupt("backup_manifest Manifest-Checksum must be string"))?;
    if !expected_digest.eq_ignore_ascii_case(stored_checksum) {
        return Err(error::corrupt(format!("backup_manifest Manifest-Checksum mismatch: computed {expected_digest}, stored {stored_checksum}")));
    }
    let files: Vec<BridgeManifestFile> = serde_json::from_value(
        obj.get("Files").ok_or_else(|| error::corrupt("backup_manifest missing \"Files\""))?.clone(),
    ).map_err(|e| error::corrupt(format!("invalid backup_manifest Files array: {e}")))?;
    let wal_ranges: Vec<BridgeWalRange> = match obj.get("WAL-Ranges") {
        Some(v) => serde_json::from_value(v.clone())
            .map_err(|e| error::corrupt(format!("invalid backup_manifest WAL-Ranges array: {e}")))?,
        None => Vec::new(),
    };
    Ok(BridgeManifest { version: MANIFEST_VERSION, files, wal_ranges, manifest_checksum: stored_checksum.to_string() })
}

struct TarWriter<W: Write> { out: W, mtime: u64 }

impl<W: Write> TarWriter<W> {
    fn write_bytes(&mut self, name: &str, data: &[u8], out_path: &Path) -> Result<String> {
        let header = build_ustar_header(name, data.len() as u64, self.mtime)?;
        self.out.write_all(&header).map_err(|e| error::write_failed(out_path, &e))?;
        self.out.write_all(data).map_err(|e| error::write_failed(out_path, &e))?;
        self.write_padding(data.len() as u64, out_path)?;
        Ok(hex_lower(&Sha256::digest(data)))
    }
    fn write_reader<R: Read>(&mut self, name: &str, mut reader: R, size: u64, out_path: &Path) -> Result<String> {
        let header = build_ustar_header(name, size, self.mtime)?;
        self.out.write_all(&header).map_err(|e| error::write_failed(out_path, &e))?;
        let (mut hasher, mut written, mut buf) = (Sha256::new(), 0u64, [0u8; 32 * 1024]);
        loop {
            let n = reader.read(&mut buf).map_err(|e| error::read_failed(out_path, &e))?;
            if n == 0 { break; }
            written = written.saturating_add(n as u64);
            if written > size {
                return Err(error::corrupt(format!("source file \"{name}\" grew during tar export")));
            }
            hasher.update(&buf[..n]);
            self.out.write_all(&buf[..n]).map_err(|e| error::write_failed(out_path, &e))?;
        }
        if written != size {
            return Err(error::corrupt(format!("source file \"{name}\" shrank during tar export")));
        }
        self.write_padding(size, out_path)?;
        Ok(hex_lower(&hasher.finalize()))
    }
    fn write_padding(&mut self, size: u64, out_path: &Path) -> Result<()> {
        let pad = (TAR_BLOCK - ((size as usize) % TAR_BLOCK)) % TAR_BLOCK;
        if pad > 0 {
            self.out.write_all(&[0u8; TAR_BLOCK][..pad]).map_err(|e| error::write_failed(out_path, &e))?;
        }
        Ok(())
    }
    fn finish(mut self, out_path: &Path) -> Result<()> {
        self.out.write_all(&[0u8; TAR_BLOCK * 2]).map_err(|e| error::write_failed(out_path, &e))?;
        self.out.flush().map_err(|e| error::write_failed(out_path, &e))
    }
}

fn validate_member_name(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('/') || name.contains(['\0', '\\'])
        || name.split('/').any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("unsafe tar member path \"{name}\"")));
    }
    Ok(())
}

fn split_ustar_name(name: &str) -> Result<(&str, &str)> {
    validate_member_name(name)?;
    if name.len() <= MAX_USTAR_NAME { return Ok(("", name)); }
    for (idx, b) in name.bytes().enumerate().rev() {
        if b == b'/' {
            let (prefix, tail) = (&name[..idx], &name[idx + 1..]);
            if prefix.len() <= MAX_USTAR_PREFIX && tail.len() <= MAX_USTAR_NAME && !tail.is_empty() {
                return Ok((prefix, tail));
            }
        }
    }
    Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, format!("tar member path \"{name}\" exceeds POSIX ustar name limit")))
}

fn build_ustar_header(name: &str, size: u64, mtime: u64) -> Result<[u8; TAR_BLOCK]> {
    if size > MAX_USTAR_SIZE {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, format!("tar member \"{name}\" exceeds ustar size limit")));
    }
    let (prefix, short_name) = split_ustar_name(name)?;
    let mut hdr = [0u8; TAR_BLOCK];
    hdr[..short_name.len()].copy_from_slice(short_name.as_bytes());
    write_octal(&mut hdr[100..108], 0o644);
    write_octal(&mut hdr[108..116], 0);
    write_octal(&mut hdr[116..124], 0);
    write_octal(&mut hdr[124..136], size);
    write_octal(&mut hdr[136..148], mtime);
    hdr[148..156].fill(b' ');
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    hdr[265..273].copy_from_slice(b"postgres");
    hdr[297..305].copy_from_slice(b"postgres");
    write_octal(&mut hdr[329..337], 0);
    write_octal(&mut hdr[337..345], 0);
    if !prefix.is_empty() { hdr[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes()); }
    let chksum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
    hdr[148..156].copy_from_slice(format!("{chksum:06o}\0 ").as_bytes());
    Ok(hdr)
}

fn write_octal(field: &mut [u8], value: u64) {
    let digits = field.len().saturating_sub(1);
    let text = format!("{value:0digits$o}");
    let bytes = text.as_bytes();
    let copy_len = bytes.len().min(digits);
    field[..copy_len].copy_from_slice(&bytes[bytes.len() - copy_len..]);
    if let Some(last) = field.last_mut() { *last = 0; }
}

fn parse_ustar_header(hdr: &[u8; TAR_BLOCK]) -> Result<(String, u64)> {
    let stored = parse_octal(&hdr[148..156], "checksum")?;
    let calc: u64 = hdr.iter().enumerate()
        .map(|(i, &b)| if (148..156).contains(&i) { u64::from(b' ') } else { u64::from(b) }).sum();
    if stored != calc {
        return Err(error::corrupt(format!("tar header checksum mismatch (expected {calc:06o}, got {stored:06o})")));
    }
    if &hdr[257..263] != b"ustar\0" && &hdr[257..263] != b"ustar " {
        return Err(error::corrupt("invalid POSIX ustar magic in tar header"));
    }
    let short_name = parse_cstr(&hdr[..100], "name")?;
    let prefix = parse_cstr(&hdr[345..500], "prefix")?;
    let full_name = if prefix.is_empty() { short_name } else { format!("{prefix}/{short_name}") };
    validate_member_name(&full_name)?;
    Ok((full_name, parse_octal(&hdr[124..136], "size")?))
}

fn parse_cstr(field: &[u8], label: &str) -> Result<String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).map(str::to_string)
        .map_err(|_| error::corrupt(format!("invalid UTF-8 in tar header {label}")))
}

fn parse_octal(field: &[u8], label: &str) -> Result<u64> {
    let trimmed: Vec<u8> = field.iter().copied().skip_while(|&b| b == b' ')
        .take_while(|&b| b != 0 && b != b' ').collect();
    if trimmed.is_empty() { return Ok(0); }
    let s = std::str::from_utf8(&trimmed).map_err(|_| error::corrupt(format!("invalid octal in {label}")))?;
    u64::from_str_radix(s, 8).map_err(|_| error::corrupt(format!("invalid octal \"{s}\" in {label}")))
}

fn read_header_or_eof<R: Read>(reader: &mut R, buf: &mut [u8; TAR_BLOCK], path: &Path) -> Result<bool> {
    let got = read_exact_or_eof(reader, buf, path)?;
    if got == 0 { return Ok(false); }
    if got != TAR_BLOCK { return Err(error::corrupt("truncated tar header block")); }
    Ok(true)
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8], path: &Path) -> Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        let n = reader.read(&mut buf[total..]).map_err(|e| error::read_failed(path, &e))?;
        if n == 0 { break; }
        total += n;
    }
    Ok(total)
}

fn format_lsn(lsn: u64) -> String { format!("{:X}/{:X}", lsn >> 32, lsn & 0xFFFF_FFFF) }

fn format_wal_filename(timeline: u32, lsn: u64) -> String {
    let seg_no = lsn / WAL_SEGMENT_BYTES;
    format!("{timeline:08X}{:08X}{:08X}", (seg_no >> 8) as u32, (seg_no & 0xFF) as u32)
}

fn format_pg_timestamp(unix_secs: u64, tz: &str) -> String {
    let (days, rem) = ((unix_secs / 86_400) as i64, unix_secs % 86_400);
    let (hour, min, sec) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (yoe as i64) + era * 400 + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02} {tz}")
}

#[cfg(not(target_arch = "wasm32"))]
fn current_unix_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
#[cfg(target_arch = "wasm32")]
fn current_unix_secs() -> u64 { 0 }

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_sample_pga(dir: &Path) -> std::path::PathBuf {
        let pga = dir.join("sample.pga");
        let bytes: Vec<u8> = (0..12_345u32).map(|i| i.wrapping_mul(31).wrapping_add(7) as u8).collect();
        std::fs::write(&pga, bytes).unwrap();
        pga
    }

    fn locate_member_data(tar: &[u8], target: &str) -> (usize, usize) {
        let mut off = 0usize;
        while off + TAR_BLOCK <= tar.len() {
            let hdr: [u8; TAR_BLOCK] = tar[off..off + TAR_BLOCK].try_into().unwrap();
            if hdr.iter().all(|&b| b == 0) { break; }
            let (name, size) = parse_ustar_header(&hdr).unwrap();
            let (data_start, data_len) = (off + TAR_BLOCK, size as usize);
            if name == target { return (data_start, data_len); }
            off = data_start + data_len.div_ceil(TAR_BLOCK) * TAR_BLOCK;
        }
        panic!("member {target} not found in tar");
    }

    #[test]
    fn export_and_verify_pg_backup_tar_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let (pga, tar_path) = (write_sample_pga(dir.path()), dir.path().join("backup.tar"));
        let manifest = export_pg_backup_tar(&pga, &tar_path, 0x0000_0001_0200_0028, 3).unwrap();
        assert_eq!((manifest.version, manifest.files.len(), manifest.manifest_checksum.len()), (2, 3, 64));
        assert_eq!((manifest.wal_ranges[0].timeline, manifest.wal_ranges[0].start_lsn.as_str()), (3, "1/2000028"));

        let tar_bytes = std::fs::read(&tar_path).unwrap();
        assert_eq!(tar_bytes.len() % TAR_BLOCK, 0);
        assert!(tar_bytes[tar_bytes.len() - TAR_BLOCK * 2..].iter().all(|&b| b == 0));

        let (lbl_off, lbl_len) = locate_member_data(&tar_bytes, MEMBER_BACKUP_LABEL);
        let label = std::str::from_utf8(&tar_bytes[lbl_off..lbl_off + lbl_len]).unwrap();
        assert!(label.contains("START WAL LOCATION: 1/2000028") && label.contains("CHECKPOINT LOCATION: 1/2000028"));
        assert!(label.contains("START TIME:") && label.contains("LABEL:"));

        let report = verify_pg_backup_tar(&tar_path).unwrap();
        assert_eq!(report.manifest_version, 2);
        assert!(report.manifest_checksum_ok && report.members_verified == 3);
        assert_eq!((report.pg_version.as_str(), report.lsn.as_str(), report.timeline), ("18", "1/2000028", 3));
        assert_eq!(report.files, vec!["pgarbor_data.pga", "PG_VERSION", "backup_label"]);
    }

    #[test]
    fn verify_detects_tampered_member_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (pga, tar_path) = (write_sample_pga(dir.path()), dir.path().join("backup.tar"));
        export_pg_backup_tar(&pga, &tar_path, 0x0100_0000, 1).unwrap();
        let mut bytes = std::fs::read(&tar_path).unwrap();
        let (data_off, _) = locate_member_data(&bytes, MEMBER_DATA);
        bytes[data_off + 17] ^= 0xFF;
        std::fs::write(&tar_path, &bytes).unwrap();
        assert!(verify_pg_backup_tar(&tar_path).unwrap_err().message.contains("SHA-256 mismatch"));
    }

    #[test]
    fn verify_detects_tampered_manifest_body_and_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let (pga, tar_path) = (write_sample_pga(dir.path()), dir.path().join("backup.tar"));
        export_pg_backup_tar(&pga, &tar_path, 0x0100_0000, 1).unwrap();
        let orig = std::fs::read(&tar_path).unwrap();
        let (man_off, man_len) = locate_member_data(&orig, MEMBER_BACKUP_MANIFEST);

        // Tamper manifest body field.
        let mut body_tampered = orig.clone();
        let needle = b"\"0/1000000\"";
        let pos = body_tampered[man_off..man_off + man_len].windows(needle.len()).position(|w| w == needle).unwrap();
        body_tampered[man_off + pos + 3] = b'2';
        std::fs::write(&tar_path, &body_tampered).unwrap();
        assert!(verify_pg_backup_tar(&tar_path).unwrap_err().message.contains("Manifest-Checksum mismatch"));

        // Tamper Manifest-Checksum hex directly.
        let mut csum_tampered = orig;
        let last_hex = csum_tampered[man_off..man_off + man_len].windows(4).rposition(|w| w == b"\" }\n").unwrap() - 1;
        let ch = csum_tampered[man_off + last_hex];
        csum_tampered[man_off + last_hex] = if ch == b'0' { b'1' } else { b'0' };
        std::fs::write(&tar_path, &csum_tampered).unwrap();
        assert!(verify_pg_backup_tar(&tar_path).unwrap_err().message.contains("Manifest-Checksum mismatch"));
    }

    #[test]
    fn long_and_unsafe_tar_filenames_are_checked() {
        assert!(build_ustar_header("../escape.pga", 0, 0).is_err());
        assert!(build_ustar_header("/abs/path.pga", 0, 0).is_err());
        assert!(build_ustar_header(&"a".repeat(260), 0, 0).is_err());
        let splittable = format!("{}/file.bin", "dir".repeat(40));
        let (parsed, size) = parse_ustar_header(&build_ustar_header(&splittable, 12, 0).unwrap()).unwrap();
        assert_eq!((parsed, size), (splittable, 12));
    }

    #[test]
    fn timestamp_and_lsn_formatting() {
        assert_eq!(format_pg_timestamp(0, "GMT"), "1970-01-01 00:00:00 GMT");
        assert_eq!(format_pg_timestamp(1_709_164_800, "UTC"), "2024-02-29 00:00:00 UTC");
        assert_eq!(format_lsn(0x0000_0000_0100_0000), "0/1000000");
        assert_eq!(format_wal_filename(1, 0x0100_0000), "000000010000000000000001");
    }
}
