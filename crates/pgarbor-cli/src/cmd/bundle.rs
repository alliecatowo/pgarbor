//! `pgarbor bundle <pack|unpack|inspect|oci-manifest>`: portable single-file `.pgabundle`
//! archives containing a JSON manifest and raw `.pga` payload bytes, plus OCI Image Manifest v1
//! emission with `oras` helper commands.
//!
//! Binary layout:
//! ```text
//! [0..8]               magic "PGABNDL1"
//! [8..12]              manifest_len (little-endian u32)
//! [12..12+len]         UTF-8 JSON BundleManifest
//! [12+len..EOF]        raw `.pga` payload bytes
//! ```
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use pgarbor::{Database, SessionOptions};
use pgarbor_branches::{DetachOptions, DetachStrategy};
use pgarbor_storage::VerifyLevel;
use serde::{Deserialize, Serialize};

use crate::cli::{
    BundleCommand, BundleInspectArgs, BundleOciManifestArgs, BundlePackArgs, BundleUnpackArgs,
};
use crate::cmd::dump::{quote_ident, text_rows};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_container_readonly, open_database, require_exists, OpenSpec};

pub const BUNDLE_MAGIC: &[u8; 8] = b"PGABNDL1";
pub const BUNDLE_FORMAT_VERSION: u32 = 1;
pub const BUNDLE_MEDIA_TYPE: &str = "application/vnd.pgarbor.db.v1";
const OCI_EMPTY_CONFIG_DIGEST: &str =
    "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
const OCI_EMPTY_CONFIG_SIZE: u64 = 2;
const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;
const IO_CHUNK: usize = 64 * 1024;

// ----------------------------------------------------------------------------- FIPS 180-4 SHA-256

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Streaming pure-Rust FIPS 180-4 SHA-256 hasher (zero external crate dependencies).
#[derive(Clone)]
pub(crate) struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub(crate) fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn sha256_file(path: &Path) -> CliResult<(String, u64)> {
    let mut file = File::open(path)
        .map_err(|e| CliError::io(&format!("could not open \"{}\"", path.display()), &e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; IO_CHUNK];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| CliError::io(&format!("could not read \"{}\"", path.display()), &e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex_encode(&hasher.finalize()), total))
}

// ----------------------------------------------------------------------------- manifest types

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleTableEntry {
    pub branch: String,
    pub table: String,
    pub rows: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleManifest {
    pub format_version: u32,
    pub created_unix_ms: u64,
    pub description: Option<String>,
    pub sha256: String,
    pub payload_bytes: u64,
    pub media_type: String,
    pub branches: Vec<String>,
    pub tables: Vec<BundleTableEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BundlePackReport {
    pub out: String,
    pub bundle_bytes: u64,
    pub manifest: BundleManifest,
}

#[derive(Debug, Clone, Serialize)]
pub struct BundleUnpackReport {
    pub input: String,
    pub out: String,
    pub sha256: String,
    pub payload_bytes: u64,
    pub container_verified: bool,
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BundleInspectReport {
    pub path: String,
    pub bundle_bytes: u64,
    pub digest_valid: bool,
    pub manifest: BundleManifest,
}

#[derive(Debug, Clone, Serialize)]
pub struct BundleOciReport {
    pub reference: String,
    pub blob_digest: String,
    pub blob_size: u64,
    pub oras_push: String,
    pub oras_pull: String,
    pub manifest: serde_json::Value,
}

// ----------------------------------------------------------------------------- dispatch

pub fn run(ctx: &mut Ctx, cmd: &BundleCommand) -> CliResult<Exit> {
    match cmd {
        BundleCommand::Pack(a) => run_pack(ctx, a),
        BundleCommand::Unpack(a) => run_unpack(ctx, a),
        BundleCommand::Inspect(a) => run_inspect(ctx, a),
        BundleCommand::OciManifest(a) => run_oci_manifest(ctx, a),
    }
}

// ----------------------------------------------------------------------------- pack

fn check_output_path(out: &Path, force: bool) -> CliResult<&Path> {
    if out.exists() && !force {
        return Err(CliError::new(
            Exit::EXISTS,
            format!("output file \"{}\" already exists", out.display()),
        )
        .with_hint("pass --force to overwrite it"));
    }
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(CliError::not_found(format!(
            "output directory \"{}\" does not exist",
            parent.display()
        )));
    }
    Ok(parent)
}

fn temp_sibling(target: &Path, tag: &str) -> PathBuf {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "bundle".to_string());
    parent.join(format!(".{name}.{tag}.{}.tmp", std::process::id()))
}

fn collect_branch_tables(db: &Database, branch: &str) -> CliResult<Vec<BundleTableEntry>> {
    let mut session = db
        .session(branch, SessionOptions::default())
        .map_err(CliError::from)?;
    let list_rows = text_rows(
        &mut session,
        "SELECT c.relname \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' AND c.relkind = 'r' \
         ORDER BY c.relname",
    )?;
    let mut table_names = Vec::new();
    for row in list_rows {
        if let Some(Some(name)) = row.into_iter().next() {
            table_names.push(name);
        }
    }
    let mut entries = Vec::with_capacity(table_names.len());
    for tbl in table_names {
        let ident = quote_ident(&tbl)?;
        let count_rows = text_rows(&mut session, &format!("SELECT count(*) FROM public.{ident}"))?;
        let count = count_rows
            .first()
            .and_then(|r| r.first())
            .and_then(|v| v.as_deref())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        entries.push(BundleTableEntry {
            branch: branch.to_string(),
            table: tbl,
            rows: count,
        });
    }
    session.close();
    Ok(entries)
}

fn collect_db_metadata(db: &Database) -> CliResult<(Vec<String>, Vec<BundleTableEntry>)> {
    let mut branches: Vec<String> = db
        .list_branches(false)
        .map_err(CliError::from)?
        .into_iter()
        .map(|b| b.name)
        .collect();
    branches.sort();
    let mut tables = Vec::new();
    for branch in &branches {
        tables.extend(collect_branch_tables(db, branch)?);
    }
    tables.sort_by(|a, b| a.branch.cmp(&b.branch).then_with(|| a.table.cmp(&b.table)));
    Ok((branches, tables))
}

fn run_pack(ctx: &mut Ctx, args: &BundlePackArgs) -> CliResult<Exit> {
    require_exists(&args.db)?;
    check_output_path(&args.out, args.force)?;

    let (exported_tmp, payload_path, branches, tables) = if let Some(branch_name) = &args.branch {
        let tmp_pga = temp_sibling(&args.out, "export");
        let _ = std::fs::remove_file(&tmp_pga);
        let export_res = (|| -> CliResult<(Vec<String>, Vec<BundleTableEntry>)> {
            let db = open_database(&args.db, &OpenSpec::read_only())?;
            let opts = DetachOptions {
                strategy: DetachStrategy::Copy,
                target_name: branch_name.clone(),
                include_snapshots: false,
                overwrite: true,
                os_filesystem: true,
                ..DetachOptions::default()
            };
            let res = db.export_branch(branch_name, &tmp_pga, &opts);
            let close_res = db.close();
            res.map_err(CliError::from)?;
            close_res.map_err(CliError::from)?;

            let exported_db = open_database(&tmp_pga, &OpenSpec::read_only())?;
            let meta_res = collect_db_metadata(&exported_db);
            let close_res = exported_db.close();
            let meta = meta_res?;
            close_res.map_err(CliError::from)?;
            Ok(meta)
        })();
        match export_res {
            Ok((b, t)) => (Some(tmp_pga.clone()), tmp_pga, b, t),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_pga);
                return Err(e);
            }
        }
    } else {
        // Hold a shared read-only lock while collecting metadata and hashing/copying bytes.
        let db = open_database(&args.db, &OpenSpec::read_only())?;
        let res = collect_db_metadata(&db);
        match res {
            Ok((b, t)) => {
                // Keep db open until write finishes? Let's write right here below!
                let write_res = write_bundle_file(
                    &args.db,
                    &args.out,
                    args.description.clone(),
                    b,
                    t,
                );
                let close_res = db.close();
                let report = write_res?;
                close_res.map_err(CliError::from)?;
                return emit_pack_report(ctx, &report);
            }
            Err(e) => {
                let _ = db.close();
                return Err(e);
            }
        }
    };

    let write_res = write_bundle_file(
        &payload_path,
        &args.out,
        args.description.clone(),
        branches,
        tables,
    );
    if let Some(tmp) = exported_tmp {
        let _ = std::fs::remove_file(tmp);
    }
    let report = write_res?;
    emit_pack_report(ctx, &report)
}

fn emit_pack_report(ctx: &mut Ctx, report: &BundlePackReport) -> CliResult<Exit> {
    if ctx.json {
        ctx.emit_json(report)?;
    } else {
        ctx.out_line(&format!(
            "packed {} ({} bytes, payload {} bytes, sha256 {}, {} branches, {} tables)",
            report.out,
            report.bundle_bytes,
            report.manifest.payload_bytes,
            report.manifest.sha256,
            report.manifest.branches.len(),
            report.manifest.tables.len(),
        ));
    }
    Ok(Exit::OK)
}

fn write_bundle_file(
    payload_path: &Path,
    out_path: &Path,
    description: Option<String>,
    branches: Vec<String>,
    tables: Vec<BundleTableEntry>,
) -> CliResult<BundlePackReport> {
    use std::io::{Seek as _, SeekFrom};

    // Single-pass read of the source payload into a private temp file while hashing it so the
    // digest in the manifest always matches the exact bytes copied into the bundle (no TOCTOU).
    let tmp_payload = temp_sibling(out_path, "payload");
    let _ = std::fs::remove_file(&tmp_payload);
    let stage_res = (|| -> CliResult<(File, String, u64)> {
        let mut src = File::open(payload_path).map_err(|e| {
            CliError::io(&format!("could not open payload \"{}\"", payload_path.display()), &e)
        })?;
        let mut staged = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&tmp_payload)
            .map_err(|e| CliError::io(&format!("could not create \"{}\"", tmp_payload.display()), &e))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; IO_CHUNK];
        let mut total = 0u64;
        loop {
            let n = src
                .read(&mut buf)
                .map_err(|e| CliError::io(&format!("could not read \"{}\"", payload_path.display()), &e))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            staged
                .write_all(&buf[..n])
                .map_err(|e| CliError::io("could not stage bundle payload", &e))?;
            total += n as u64;
        }
        staged
            .seek(SeekFrom::Start(0))
            .map_err(|e| CliError::io("could not rewind staged bundle payload", &e))?;
        Ok((staged, hex_encode(&hasher.finalize()), total))
    })();
    let (mut staged_payload, sha256, payload_bytes) = match stage_res {
        Ok(res) => res,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_payload);
            return Err(e);
        }
    };

    let manifest = BundleManifest {
        format_version: BUNDLE_FORMAT_VERSION,
        created_unix_ms: crate::humanize::now_unix_ms(),
        description,
        sha256,
        payload_bytes,
        media_type: BUNDLE_MEDIA_TYPE.to_string(),
        branches,
        tables,
    };
    let manifest_bytes = match serde_json::to_vec(&manifest) {
        Ok(b) => b,
        Err(e) => {
            drop(staged_payload);
            let _ = std::fs::remove_file(&tmp_payload);
            return Err(CliError::internal(format!("could not serialize bundle manifest: {e}")));
        }
    };
    let manifest_len = match u32::try_from(manifest_bytes.len()) {
        Ok(n) => n,
        Err(_) => {
            drop(staged_payload);
            let _ = std::fs::remove_file(&tmp_payload);
            return Err(CliError::internal("bundle manifest exceeds 4 GiB"));
        }
    };

    let tmp_bundle = temp_sibling(out_path, "bundle");
    let _ = std::fs::remove_file(&tmp_bundle);
    let write_res = (|| -> CliResult<u64> {
        let mut dst = File::create(&tmp_bundle).map_err(|e| {
            CliError::io(&format!("could not create \"{}\"", tmp_bundle.display()), &e)
        })?;
        dst.write_all(BUNDLE_MAGIC)
            .map_err(|e| CliError::io("could not write bundle magic", &e))?;
        dst.write_all(&manifest_len.to_le_bytes())
            .map_err(|e| CliError::io("could not write bundle manifest length", &e))?;
        dst.write_all(&manifest_bytes)
            .map_err(|e| CliError::io("could not write bundle manifest", &e))?;
        let copied = std::io::copy(&mut staged_payload, &mut dst)
            .map_err(|e| CliError::io("could not write bundle payload", &e))?;
        if copied != payload_bytes {
            return Err(CliError::failure(format!(
                "staged payload changed size while packing (expected {payload_bytes} bytes, copied {copied})"
            )));
        }
        dst.sync_all()
            .map_err(|e| CliError::io("could not sync bundle file", &e))?;
        Ok(BUNDLE_MAGIC.len() as u64 + 4 + manifest_bytes.len() as u64 + copied)
    })();
    drop(staged_payload);
    let _ = std::fs::remove_file(&tmp_payload);

    let bundle_bytes = match write_res {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_bundle);
            return Err(e);
        }
    };
    if let Err(e) = std::fs::rename(&tmp_bundle, out_path) {
        let _ = std::fs::remove_file(&tmp_bundle);
        return Err(CliError::io(
            &format!("could not write bundle \"{}\"", out_path.display()),
            &e,
        ));
    }

    Ok(BundlePackReport {
        out: out_path.display().to_string(),
        bundle_bytes,
        manifest,
    })
}

// ----------------------------------------------------------------------------- reading header

fn open_and_read_manifest(path: &Path) -> CliResult<(File, BundleManifest, u64)> {
    let mut file = File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CliError::not_found(format!("bundle file \"{}\" does not exist", path.display()))
        } else {
            CliError::io(&format!("could not open bundle \"{}\"", path.display()), &e)
        }
    })?;
    let bundle_bytes = file
        .metadata()
        .map_err(|e| CliError::io(&format!("could not stat bundle \"{}\"", path.display()), &e))?
        .len();

    let mut magic = [0u8; 8];
    file.read_exact(&mut magic).map_err(|_| {
        CliError::new(
            Exit::CORRUPT,
            format!("bundle \"{}\" is truncated or not a PGArbor bundle", path.display()),
        )
    })?;
    if &magic != BUNDLE_MAGIC {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!("file \"{}\" is not a valid PGArbor bundle (bad magic header)", path.display()),
        ));
    }

    let mut len_bytes = [0u8; 4];
    file.read_exact(&mut len_bytes).map_err(|_| {
        CliError::new(
            Exit::CORRUPT,
            format!("bundle \"{}\" is truncated in manifest length", path.display()),
        )
    })?;
    let manifest_len = u32::from_le_bytes(len_bytes) as usize;
    if manifest_len == 0 || manifest_len > MAX_MANIFEST_BYTES {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!("bundle \"{}\" has invalid manifest length ({manifest_len} bytes)", path.display()),
        ));
    }
    let header_len = 12u64 + manifest_len as u64;
    if header_len > bundle_bytes {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!("bundle \"{}\" is truncated before end of manifest", path.display()),
        ));
    }
    let mut manifest_buf = vec![0u8; manifest_len];
    file.read_exact(&mut manifest_buf).map_err(|_| {
        CliError::new(
            Exit::CORRUPT,
            format!("bundle \"{}\" is truncated in manifest JSON", path.display()),
        )
    })?;
    let manifest: BundleManifest = serde_json::from_slice(&manifest_buf).map_err(|e| {
        CliError::new(
            Exit::CORRUPT,
            format!("bundle \"{}\" has invalid manifest JSON: {e}", path.display()),
        )
    })?;
    if manifest.format_version != BUNDLE_FORMAT_VERSION {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!(
                "bundle \"{}\" has unsupported format version {} (expected {BUNDLE_FORMAT_VERSION})",
                path.display(),
                manifest.format_version
            ),
        ));
    }
    let remaining = bundle_bytes - header_len;
    if manifest.payload_bytes != remaining {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!(
                "bundle \"{}\" payload size mismatch: manifest says {} bytes, file has {remaining} bytes",
                path.display(),
                manifest.payload_bytes
            ),
        ));
    }
    Ok((file, manifest, bundle_bytes))
}

fn hash_remaining(file: &mut File) -> CliResult<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; IO_CHUNK];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| CliError::io("could not read bundle payload", &e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex_encode(&hasher.finalize()), total))
}

// ----------------------------------------------------------------------------- unpack

fn run_unpack(ctx: &mut Ctx, args: &BundleUnpackArgs) -> CliResult<Exit> {
    check_output_path(&args.out, args.force)?;
    let (mut file, manifest, _bundle_bytes) = open_and_read_manifest(&args.bundle)?;

    let tmp_out = temp_sibling(&args.out, "unpack");
    let _ = std::fs::remove_file(&tmp_out);
    let unpack_res = (|| -> CliResult<String> {
        let mut dst = File::create(&tmp_out).map_err(|e| {
            CliError::io(&format!("could not create \"{}\"", tmp_out.display()), &e)
        })?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; IO_CHUNK];
        let mut copied = 0u64;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| CliError::io("could not read bundle payload", &e))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            dst.write_all(&buf[..n])
                .map_err(|e| CliError::io("could not write unpacked database", &e))?;
            copied += n as u64;
        }
        if copied != manifest.payload_bytes {
            return Err(CliError::new(
                Exit::CORRUPT,
                format!(
                    "bundle payload size mismatch: expected {} bytes, read {copied} bytes",
                    manifest.payload_bytes
                ),
            ));
        }
        let actual_sha = hex_encode(&hasher.finalize());
        if !actual_sha.eq_ignore_ascii_case(&manifest.sha256) {
            return Err(CliError::new(
                Exit::CORRUPT,
                format!(
                    "bundle SHA-256 verification failed: expected {}, got {actual_sha}",
                    manifest.sha256
                ),
            ));
        }
        dst.sync_all()
            .map_err(|e| CliError::io("could not sync unpacked database", &e))?;
        drop(dst);

        if args.verify {
            let container = open_container_readonly(&tmp_out, VerifyLevel::Full)?;
            drop(container);
        }
        Ok(actual_sha)
    })();

    let actual_sha = match unpack_res {
        Ok(sha) => sha,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_out);
            return Err(e);
        }
    };

    if let Err(e) = std::fs::rename(&tmp_out, &args.out) {
        let _ = std::fs::remove_file(&tmp_out);
        return Err(CliError::io(
            &format!("could not move unpacked database to \"{}\"", args.out.display()),
            &e,
        ));
    }

    let report = BundleUnpackReport {
        input: args.bundle.display().to_string(),
        out: args.out.display().to_string(),
        sha256: actual_sha,
        payload_bytes: manifest.payload_bytes,
        container_verified: args.verify,
        branches: manifest.branches,
    };
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "unpacked {} -> {} ({} bytes, sha256 {} verified)",
            report.input, report.out, report.payload_bytes, report.sha256
        ));
    }
    Ok(Exit::OK)
}

// ----------------------------------------------------------------------------- inspect

fn run_inspect(ctx: &mut Ctx, args: &BundleInspectArgs) -> CliResult<Exit> {
    let (mut file, manifest, bundle_bytes) = open_and_read_manifest(&args.bundle)?;
    let (actual_sha, _) = hash_remaining(&mut file)?;
    let digest_valid = actual_sha.eq_ignore_ascii_case(&manifest.sha256);

    let report = BundleInspectReport {
        path: args.bundle.display().to_string(),
        bundle_bytes,
        digest_valid,
        manifest,
    };
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!("bundle:      {}", report.path));
        ctx.out_line(&format!("format:      v{} ({})", report.manifest.format_version, report.manifest.media_type));
        if let Some(desc) = &report.manifest.description {
            ctx.out_line(&format!("description: {desc}"));
        }
        ctx.out_line(&format!(
            "size:        {} bytes (payload {} bytes)",
            report.bundle_bytes, report.manifest.payload_bytes
        ));
        ctx.out_line(&format!(
            "sha256:      {} ({})",
            report.manifest.sha256,
            if report.digest_valid { "valid" } else { "MISMATCH" }
        ));
        ctx.out_line(&format!("created:     {}", report.manifest.created_unix_ms));
        ctx.out_line(&format!("branches:    {}", report.manifest.branches.join(", ")));
        if report.manifest.tables.is_empty() {
            ctx.out_line("tables:      (none)");
        } else {
            ctx.out_line("tables:");
            for t in &report.manifest.tables {
                ctx.out_line(&format!("  {}.public.{}: {} rows", t.branch, t.table, t.rows));
            }
        }
    }
    if !digest_valid {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!(
                "bundle SHA-256 mismatch: expected {}, got {actual_sha}",
                report.manifest.sha256
            ),
        ));
    }
    Ok(Exit::OK)
}

// ----------------------------------------------------------------------------- oci-manifest

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b':' | b'@' | b'+' | b'=' | b'-'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn run_oci_manifest(ctx: &mut Ctx, args: &BundleOciManifestArgs) -> CliResult<Exit> {
    let reference = args.reference.trim();
    if reference.is_empty() || reference.contains(char::is_whitespace) {
        return Err(CliError::usage(
            "invalid --ref: expected REGISTRY/REPO:TAG with no whitespace",
        ));
    }
    let (mut file, bundle_manifest, _bundle_bytes) = open_and_read_manifest(&args.bundle)?;
    let (actual_payload_sha, _) = hash_remaining(&mut file)?;
    if !actual_payload_sha.eq_ignore_ascii_case(&bundle_manifest.sha256) {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!(
                "bundle SHA-256 verification failed: expected {}, got {actual_payload_sha}",
                bundle_manifest.sha256
            ),
        ));
    }
    drop(file);
    let (bundle_sha, bundle_size) = sha256_file(&args.bundle)?;
    let blob_digest = format!("sha256:{bundle_sha}");
    let title = args
        .bundle
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "database.pgabundle".to_string());

    let mut annotations = serde_json::Map::new();
    annotations.insert(
        "org.opencontainers.image.ref.name".to_string(),
        serde_json::Value::String(reference.to_string()),
    );
    annotations.insert(
        "io.pgarbor.bundle.format_version".to_string(),
        serde_json::Value::String(bundle_manifest.format_version.to_string()),
    );
    annotations.insert(
        "io.pgarbor.bundle.payload_sha256".to_string(),
        serde_json::Value::String(bundle_manifest.sha256.clone()),
    );
    annotations.insert(
        "io.pgarbor.bundle.payload_bytes".to_string(),
        serde_json::Value::String(bundle_manifest.payload_bytes.to_string()),
    );
    if let Some(desc) = &bundle_manifest.description {
        annotations.insert(
            "org.opencontainers.image.description".to_string(),
            serde_json::Value::String(desc.clone()),
        );
    }

    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "artifactType": BUNDLE_MEDIA_TYPE,
        "config": {
            "mediaType": "application/vnd.oci.empty.v1+json",
            "digest": OCI_EMPTY_CONFIG_DIGEST,
            "size": OCI_EMPTY_CONFIG_SIZE
        },
        "layers": [
            {
                "mediaType": BUNDLE_MEDIA_TYPE,
                "digest": blob_digest,
                "size": bundle_size,
                "annotations": {
                    "org.opencontainers.image.title": title
                }
            }
        ],
        "annotations": annotations
    });

    let ref_q = shell_quote(reference);
    let blob_arg_q = shell_quote(&format!("{}:{BUNDLE_MEDIA_TYPE}", args.bundle.display()));
    let oras_push = format!(
        "oras push --artifact-type {BUNDLE_MEDIA_TYPE} {ref_q} {blob_arg_q}"
    );
    let oras_pull = format!("oras pull {ref_q}");

    let report = BundleOciReport {
        reference: reference.to_string(),
        blob_digest,
        blob_size: bundle_size,
        oras_push,
        oras_pull,
        manifest,
    };

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        let text = serde_json::to_string_pretty(&report.manifest)
            .map_err(|e| CliError::internal(format!("could not serialize OCI manifest: {e}")))?;
        ctx.out_line(&text);
        ctx.out_line("");
        ctx.out_line(&format!("# push: {}", report.oras_push));
        ctx.out_line(&format!("# pull: {}", report.oras_pull));
    }
    Ok(Exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            hex_encode(&sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode(&sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_encode(&sha256_bytes(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Verify chunked streaming across the 64-byte block boundary.
        let mut h = Sha256::new();
        h.update(b"abcdbcdecdefdefgefghfghighij");
        h.update(b"hijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            hex_encode(&h.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn bundle_header_round_trip_and_corruption_detection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let payload = dir.path().join("fake.pga");
        let bundle = dir.path().join("out.pgabundle");
        std::fs::write(&payload, b"hello world payload").expect("write payload");
        let pack = write_bundle_file(
            &payload,
            &bundle,
            Some("seed".to_string()),
            vec!["main".to_string()],
            vec![BundleTableEntry {
                branch: "main".to_string(),
                table: "users".to_string(),
                rows: 3,
            }],
        )
        .expect("pack");
        assert_eq!(pack.manifest.media_type, BUNDLE_MEDIA_TYPE);

        let (mut f, manifest, _) = open_and_read_manifest(&bundle).expect("read");
        assert_eq!(manifest, pack.manifest);
        let (sha, len) = hash_remaining(&mut f).expect("hash");
        assert_eq!(sha, manifest.sha256);
        assert_eq!(len, manifest.payload_bytes);

        // Bad magic rejected.
        let bad = dir.path().join("bad.pgabundle");
        std::fs::write(&bad, b"NOTABNDL\x02\x00\x00\x00{}").expect("write bad");
        assert_eq!(open_and_read_manifest(&bad).unwrap_err().exit, Exit::CORRUPT);

        // Flip one payload byte and confirm digest check detects it.
        let mut raw = std::fs::read(&bundle).expect("read raw");
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        let tampered = dir.path().join("tampered.pgabundle");
        std::fs::write(&tampered, &raw).expect("write tampered");
        let (mut tf, tm, _) = open_and_read_manifest(&tampered).expect("header still valid");
        let (tsha, _) = hash_remaining(&mut tf).expect("hash tampered");
        assert_ne!(tsha, tm.sha256);

        // oci-manifest rejects tampered payload.
        let mut ctx = Ctx::with_sinks(false, Box::new(Vec::new()), Box::new(Vec::new()));
        let oci_err = run_oci_manifest(
            &mut ctx,
            &BundleOciManifestArgs {
                bundle: tampered,
                reference: "ghcr.io/example/db:v1".to_string(),
            },
        )
        .expect_err("tampered payload must fail oci-manifest");
        assert_eq!(oci_err.exit, Exit::CORRUPT);

        // Unsupported format_version rejected.
        let mut bad_manifest = manifest.clone();
        bad_manifest.format_version = BUNDLE_FORMAT_VERSION + 1;
        let bad_json = serde_json::to_vec(&bad_manifest).expect("json");
        let mut bad_ver = Vec::new();
        bad_ver.extend_from_slice(BUNDLE_MAGIC);
        bad_ver.extend_from_slice(&(bad_json.len() as u32).to_le_bytes());
        bad_ver.extend_from_slice(&bad_json);
        bad_ver.extend_from_slice(b"hello world payload");
        let bad_ver_path = dir.path().join("v2.pgabundle");
        std::fs::write(&bad_ver_path, bad_ver).expect("write v2");
        assert_eq!(open_and_read_manifest(&bad_ver_path).unwrap_err().exit, Exit::CORRUPT);
    }

    #[test]
    fn shell_quote_escapes_special_characters() {
        assert_eq!(shell_quote("ghcr.io/org/db:1.0"), "ghcr.io/org/db:1.0");
        assert_eq!(shell_quote("my dir/db$(id).pgabundle"), "'my dir/db$(id).pgabundle'");
        assert_eq!(shell_quote("it's.pgabundle"), "'it'\\''s.pgabundle'");
    }
}
