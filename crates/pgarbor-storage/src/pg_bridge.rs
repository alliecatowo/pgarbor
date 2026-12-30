//! PostgreSQL `pg_basebackup`-compatible tar + `backup_manifest` v2 bridge (`#196`).
//!
//! Exports a single-file PGArbor `.pga` container into a POSIX ustar tar archive
//! containing `pgarbor_data.pga`, `PG_VERSION` (`"18\n"`), `backup_label`, and
//! `backup_manifest` (PostgreSQL Backup Manifest v2 JSON with SHA-256 member
//! checksums and trailing `Manifest-Checksum`). Zero extra dependencies.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pgarbor_common::{PgError, Result, SqlState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error;
use crate::io::{parent_dir, sibling_path, FileIo};

#[path = "pg_bridge_tar.rs"]
mod tar;
use self::tar::{
    format_lsn, format_pg_timestamp, format_wal_filename, hex_lower, parse_ustar_header,
    read_exact_or_eof, read_header_or_eof, validate_member_name, TarWriter, MAX_USTAR_SIZE,
    TAR_BLOCK,
};

const MAX_METADATA_MEMBER: u64 = 16 * 1024 * 1024;
const MANIFEST_VERSION: u32 = 2;
const CHECKSUM_ALGO_SHA256: &str = "SHA256";
const PG_MAJOR_VERSION: &str = "18";
const MEMBER_DATA: &str = "pgarbor_data.pga";
const MEMBER_PG_VERSION: &str = "PG_VERSION";
const MEMBER_BACKUP_LABEL: &str = "backup_label";
const MEMBER_BACKUP_MANIFEST: &str = "backup_manifest";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempTarCleanup {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempTarCleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct LockedFileReader {
    file: Box<dyn FileIo>,
    offset: u64,
    limit: u64,
}

impl Read for LockedFileReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.offset >= self.limit || buf.is_empty() {
            return Ok(0);
        }
        let max_len = (self.limit - self.offset).min(buf.len() as u64) as usize;
        let n = self.file.read_at(self.offset, &mut buf[..max_len])?;
        self.offset += n as u64;
        Ok(n)
    }
}

fn open_shared_pga(pga_path: &Path) -> Result<(Box<dyn FileIo>, u64)> {
    #[cfg(target_arch = "wasm32")]
    { Err(error::open_failed(pga_path, &io::Error::new(io::ErrorKind::Unsupported, "filesystem unavailable on wasm32"))) }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use crate::io::{LockMode, OpenMode, Vfs};
        let file = crate::io::OsVfs.open(pga_path, OpenMode::ReadOnly).map_err(|e| error::open_failed(pga_path, &e))?;
        file.try_lock(LockMode::Shared).map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock { error::locked(pga_path) }
            else { PgError::io(&format!("could not lock database file \"{}\"", pga_path.display()), &e) }
        })?;
        let size = file.len().map_err(|e| error::read_failed(pga_path, &e))?;
        Ok((file, size))
    }
}

fn create_temp_tar(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
    opts.open(path)
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> { File::open(dir)?.sync_all() }
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> { Ok(()) }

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
    let (pga_file, pga_size) = open_shared_pga(pga_path)?;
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

    let tmp_path = sibling_path(
        out_tar_path,
        &format!(".bridge-tmp-{}-{}", std::process::id(), TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)),
    );
    let out_file = create_temp_tar(&tmp_path).map_err(|e| error::open_failed(&tmp_path, &e))?;
    let mut cleanup = TempTarCleanup { path: tmp_path.clone(), armed: true };
    let mut tar = TarWriter { out: BufWriter::new(out_file), mtime: now_secs };
    let pga_reader = LockedFileReader { file: pga_file, offset: 0, limit: pga_size };
    let pga_hash = tar.write_reader(MEMBER_DATA, pga_reader, pga_size, pga_path, &tmp_path)?;
    let pg_ver_hash = tar.write_bytes(MEMBER_PG_VERSION, &pg_version_bytes, &tmp_path)?;
    let label_hash = tar.write_bytes(MEMBER_BACKUP_LABEL, &backup_label_bytes, &tmp_path)?;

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
    tar.write_bytes(MEMBER_BACKUP_MANIFEST, &manifest_bytes, &tmp_path)?;
    let out_file = tar.finish(&tmp_path)?.into_inner().map_err(|e| error::write_failed(&tmp_path, e.error()))?;
    out_file.sync_all().map_err(|e| error::fsync_failed(&tmp_path, &e))?;
    #[cfg(not(target_arch = "wasm32"))]
    drop(out_file);
    fs::rename(&tmp_path, out_tar_path).map_err(|e| error::rename_failed(&tmp_path, out_tar_path, &e))?;
    cleanup.armed = false;
    let dir = parent_dir(out_tar_path);
    sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;

    Ok(BridgeManifest { version: MANIFEST_VERSION, files, wal_ranges, manifest_checksum })
}

/// Parse a `pg_bridge` tar archive and verify every member's SHA-256 and `Manifest-Checksum`.
pub fn verify_pg_backup_tar(tar_path: &Path) -> Result<BridgeVerifyReport> {
    let file = File::open(tar_path).map_err(|e| error::open_failed(tar_path, &e))?;
    let mut reader = BufReader::new(file);
    let mut member_hashes: BTreeMap<String, (u64, String)> = BTreeMap::new();
    let (mut pg_ver_raw, mut label_raw, mut manifest_raw) = (None, None, None);
    let mut header = [0u8; TAR_BLOCK];
    let mut buf = vec![0u8; 32 * 1024];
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
        let (mut hasher, mut captured, mut remaining) = (Sha256::new(), Vec::new(), size);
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
    let (mut manifest_paths, mut total_bytes_verified) = (BTreeSet::new(), 0u64);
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
        manifest_paths.insert(entry.path.clone());
    }
    for name in member_hashes.keys() {
        if name != MEMBER_BACKUP_MANIFEST && !manifest_paths.contains(name) {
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
    let (obj, checksum_key_pos, checksum_end_pos) = parse_strict_manifest_obj(text)?;
    let trailing = text[checksum_end_pos..].trim_start();
    if !trailing.starts_with('}') || !trailing[1..].trim().is_empty() {
        return Err(error::corrupt("unexpected tokens after \"Manifest-Checksum\" in backup_manifest"));
    }
    let expected_digest = hex_lower(&Sha256::digest(&raw[..checksum_key_pos]));
    let version_u64 = obj.get("PostgreSQL-Backup-Manifest-Version").and_then(serde_json::Value::as_u64)
        .ok_or_else(|| error::corrupt("backup_manifest missing version"))?;
    if version_u64 != u64::from(MANIFEST_VERSION) {
        return Err(error::corrupt(format!("unsupported PostgreSQL-Backup-Manifest-Version {version_u64}")));
    }
    let stored_checksum = obj.get("Manifest-Checksum").and_then(serde_json::Value::as_str)
        .ok_or_else(|| error::corrupt("backup_manifest Manifest-Checksum must be string"))?;
    if stored_checksum.len() != 64 || !stored_checksum.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error::corrupt("backup_manifest Manifest-Checksum must be 64 hex characters"));
    }
    if !expected_digest.eq_ignore_ascii_case(stored_checksum) {
        return Err(error::corrupt(format!("backup_manifest Manifest-Checksum mismatch: computed {expected_digest}, stored {stored_checksum}")));
    }
    let files: Vec<BridgeManifestFile> = serde_json::from_value(
        obj.get("Files").ok_or_else(|| error::corrupt("backup_manifest missing \"Files\""))?.clone(),
    ).map_err(|e| error::corrupt(format!("invalid backup_manifest Files array: {e}")))?;
    let mut seen_paths = BTreeSet::new();
    for entry in &files {
        validate_member_name(&entry.path)?;
        if !seen_paths.insert(entry.path.as_str()) {
            return Err(error::corrupt(format!("duplicate manifest file entry \"{}\"", entry.path)));
        }
    }
    let wal_ranges: Vec<BridgeWalRange> = match obj.get("WAL-Ranges") {
        Some(v) => serde_json::from_value(v.clone())
            .map_err(|e| error::corrupt(format!("invalid backup_manifest WAL-Ranges array: {e}")))?,
        None => Vec::new(),
    };
    Ok(BridgeManifest { version: MANIFEST_VERSION, files, wal_ranges, manifest_checksum: stored_checksum.to_string() })
}

type ParsedManifestObj = (serde_json::Map<String, serde_json::Value>, Option<usize>, Option<usize>);

fn parse_strict_manifest_obj(text: &str) -> Result<(serde_json::Map<String, serde_json::Value>, usize, usize)> {
    struct Cur<'a> { s: &'a [u8], pos: usize }
    impl<'a> Cur<'a> {
        fn ws(&mut self) { while self.pos < self.s.len() && matches!(self.s[self.pos], b' ' | b'\t' | b'\r' | b'\n') { self.pos += 1; } }
        fn eat(&mut self, b: u8) -> Result<()> {
            self.ws();
            if self.s.get(self.pos) != Some(&b) { return Err(error::corrupt(format!("invalid backup_manifest JSON: expected '{}'", b as char))); }
            self.pos += 1; Ok(())
        }
        fn parse_str(&mut self) -> Result<String> {
            let start = { self.ws(); self.pos };
            self.eat(b'"')?;
            while self.pos < self.s.len() {
                match self.s[self.pos] {
                    b'"' => { self.pos += 1; return serde_json::from_slice(&self.s[start..self.pos]).map_err(|e| error::corrupt(format!("invalid backup_manifest JSON string: {e}"))); }
                    b'\\' => self.pos = self.pos.saturating_add(2),
                    _ => self.pos += 1,
                }
            }
            Err(error::corrupt("unterminated backup_manifest JSON string"))
        }
        fn parse_val(&mut self, depth: usize) -> Result<serde_json::Value> {
            if depth > 64 { return Err(error::corrupt("backup_manifest JSON nesting too deep")); }
            self.ws();
            match self.s.get(self.pos).copied() {
                Some(b'{') => self.parse_obj(depth + 1).map(|(m, _, _)| serde_json::Value::Object(m)),
                Some(b'[') => {
                    self.pos += 1; let mut arr = Vec::new(); self.ws();
                    if self.s.get(self.pos) != Some(&b']') {
                        loop { arr.push(self.parse_val(depth + 1)?); self.ws(); if self.s.get(self.pos) == Some(&b',') { self.pos += 1; } else { break; } }
                    }
                    self.eat(b']')?; Ok(serde_json::Value::Array(arr))
                }
                Some(b'"') => self.parse_str().map(serde_json::Value::String),
                Some(_) => {
                    let start = self.pos;
                    while self.pos < self.s.len() && !matches!(self.s[self.pos], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') { self.pos += 1; }
                    serde_json::from_slice(&self.s[start..self.pos]).map_err(|e| error::corrupt(format!("invalid backup_manifest JSON value: {e}")))
                }
                None => Err(error::corrupt("unexpected EOF in backup_manifest JSON")),
            }
        }
        fn parse_obj(&mut self, depth: usize) -> Result<ParsedManifestObj> {
            self.eat(b'{')?;
            let (mut map, mut csum_start, mut csum_end) = (serde_json::Map::new(), None, None);
            self.ws();
            if self.s.get(self.pos) != Some(&b'}') {
                loop {
                    self.ws(); let key_pos = self.pos; let key = self.parse_str()?; self.eat(b':')?;
                    let val = self.parse_val(depth + 1)?;
                    if depth == 0 && key == "Manifest-Checksum" { (csum_start, csum_end) = (Some(key_pos), Some(self.pos)); }
                    if map.insert(key.clone(), val).is_some() { return Err(error::corrupt(format!("duplicate JSON key \"{key}\" in backup_manifest"))); }
                    self.ws();
                    if self.s.get(self.pos) == Some(&b',') { self.pos += 1; } else { break; }
                }
            }
            self.eat(b'}')?; Ok((map, csum_start, csum_end))
        }
    }
    let mut cur = Cur { s: text.as_bytes(), pos: 0 };
    let (map, csum_start, csum_end) = cur.parse_obj(0)?;
    cur.ws();
    if cur.pos != cur.s.len() { return Err(error::corrupt("trailing bytes in backup_manifest JSON")); }
    let start = csum_start.ok_or_else(|| error::corrupt("backup_manifest missing \"Manifest-Checksum\""))?;
    let end = csum_end.ok_or_else(|| error::corrupt("backup_manifest missing \"Manifest-Checksum\""))?;
    Ok((map, start, end))
}

#[cfg(not(target_arch = "wasm32"))]
fn current_unix_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
#[cfg(target_arch = "wasm32")]
fn current_unix_secs() -> u64 { 0 }

#[cfg(test)]
#[path = "pg_bridge_tests.rs"]
mod tests;
