//! `pgarbor pg-tar <export|verify>`: export and verify `pg_basebackup`-compatible POSIX ustar
//! tar archives with PostgreSQL `backup_manifest` v2 (`pgarbor_storage::pg_bridge`).
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::{Args, Subcommand};
use pgarbor_storage::pg_bridge::{export_pg_backup_tar, verify_pg_backup_tar};
use pgarbor_storage::VerifyLevel;
use serde::Serialize;

use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_container_readonly, require_exists};

#[derive(Subcommand, Debug)]
pub enum PgTarCommand {
    /// Export a database file as a pg_basebackup-compatible tar archive.
    #[command(after_help = "Examples:\n  pgarbor pg-tar export app.pga backup.tar\n  pgarbor pg-tar export app.pga backup.tar --lsn 0/1000000 --timeline 2")]
    Export(PgTarExportArgs),
    /// Verify SHA-256 member checksums and backup_manifest v2 of a tar archive.
    #[command(after_help = "Examples:\n  pgarbor pg-tar verify backup.tar\n  pgarbor --json pg-tar verify backup.tar")]
    Verify(PgTarVerifyArgs),
}

#[derive(Args, Debug, Clone)]
pub struct PgTarExportArgs {
    /// Database `.pga` file to export.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
    /// Output POSIX ustar `.tar` archive path.
    #[arg(value_name = "OUT.tar")]
    pub out: PathBuf,
    /// WAL LSN to record in backup_label and backup_manifest (hex X/Y or integer).
    #[arg(long, value_name = "LSN")]
    pub lsn: Option<String>,
    /// Timeline ID to record in backup_label and backup_manifest.
    #[arg(long, default_value_t = 1, value_name = "N")]
    pub timeline: u32,
    /// Overwrite an existing output tar archive.
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug, Clone)]
pub struct PgTarVerifyArgs {
    /// Path to the pg_basebackup-compatible `.tar` archive to verify.
    #[arg(value_name = "TAR")]
    pub tar: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
struct ExportReportJson {
    source: String,
    out: String,
    manifest_version: u32,
    manifest_checksum: String,
    lsn: String,
    timeline: u32,
    files: Vec<ExportFileJson>,
}

#[derive(Debug, Clone, Serialize)]
struct ExportFileJson {
    path: String,
    size: u64,
    checksum_algorithm: String,
    checksum: String,
}

#[derive(Debug, Clone, Serialize)]
struct VerifyReportJson {
    tar: String,
    manifest_version: u32,
    manifest_checksum_ok: bool,
    members_verified: usize,
    total_bytes_verified: u64,
    pg_version: String,
    lsn: String,
    timeline: u32,
    files: Vec<String>,
}

pub fn run(ctx: &mut Ctx, cmd: &PgTarCommand) -> CliResult<Exit> {
    match cmd {
        PgTarCommand::Export(args) => run_export(ctx, args),
        PgTarCommand::Verify(args) => run_verify(ctx, args),
    }
}

fn parse_lsn_arg(raw: &str) -> CliResult<u64> {
    let trimmed = raw.trim();
    if let Some((hi, lo)) = trimmed.split_once('/') {
        let hi_val = u32::from_str_radix(hi.trim(), 16).map_err(|_| {
            CliError::usage(format!("invalid LSN \"{raw}\": expected hex X/Y or integer"))
        })?;
        let lo_val = u32::from_str_radix(lo.trim(), 16).map_err(|_| {
            CliError::usage(format!("invalid LSN \"{raw}\": expected hex X/Y or integer"))
        })?;
        return Ok((u64::from(hi_val) << 32) | u64::from(lo_val));
    }
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16).map_err(|_| {
            CliError::usage(format!("invalid LSN \"{raw}\": expected hex X/Y or integer"))
        });
    }
    trimmed.parse::<u64>().map_err(|_| {
        CliError::usage(format!("invalid LSN \"{raw}\": expected hex X/Y or integer"))
    })
}

fn check_out_path(out: &Path, force: bool) -> CliResult<&Path> {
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

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn create_temp_sibling(parent: &Path, out: &Path) -> CliResult<PathBuf> {
    let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "backup.tar".to_string());
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.pgtar.{pid}.{seq}.tmp"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        match opts.open(&candidate) {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(CliError::io(&format!("could not create temp file \"{}\"", candidate.display()), &e)),
        }
    }
    Err(CliError::internal("could not allocate unique temp file for pg-tar export"))
}

fn run_export(ctx: &mut Ctx, args: &PgTarExportArgs) -> CliResult<Exit> {
    require_exists(&args.file)?;
    let parent = check_out_path(&args.out, args.force)?;
    let lsn = match args.lsn.as_deref() {
        Some(raw) => parse_lsn_arg(raw)?,
        None => {
            let container = open_container_readonly(&args.file, VerifyLevel::Roots)?;
            container.snapshot().commit_seq().0
        }
    };
    let tmp_path = create_temp_sibling(parent, &args.out)?;
    let manifest = match export_pg_backup_tar(&args.file, &tmp_path, lsn, args.timeline) {
        Ok(m) => m,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(CliError::from(err));
        }
    };
    if let Err(err) = std::fs::rename(&tmp_path, &args.out) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(CliError::io(
            &format!("could not write tar archive \"{}\"", args.out.display()),
            &err,
        ));
    }

    let lsn_str = manifest
        .wal_ranges
        .first()
        .map(|w| w.start_lsn.clone())
        .unwrap_or_else(|| "0/0".to_string());
    let report = ExportReportJson {
        source: args.file.display().to_string(),
        out: args.out.display().to_string(),
        manifest_version: manifest.version,
        manifest_checksum: manifest.manifest_checksum,
        lsn: lsn_str,
        timeline: args.timeline,
        files: manifest
            .files
            .into_iter()
            .map(|f| ExportFileJson {
                path: f.path,
                size: f.size,
                checksum_algorithm: f.checksum_algorithm,
                checksum: f.checksum,
            })
            .collect(),
    };

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "exported {} -> {} (manifest v{}, {} files, lsn {}, timeline {}, checksum {})",
            report.source,
            report.out,
            report.manifest_version,
            report.files.len(),
            report.lsn,
            report.timeline,
            report.manifest_checksum,
        ));
    }
    Ok(Exit::OK)
}

fn run_verify(ctx: &mut Ctx, args: &PgTarVerifyArgs) -> CliResult<Exit> {
    require_exists(&args.tar)?;
    let verified = verify_pg_backup_tar(&args.tar).map_err(CliError::from)?;
    let report = VerifyReportJson {
        tar: args.tar.display().to_string(),
        manifest_version: verified.manifest_version,
        manifest_checksum_ok: verified.manifest_checksum_ok,
        members_verified: verified.members_verified,
        total_bytes_verified: verified.total_bytes_verified,
        pg_version: verified.pg_version,
        lsn: verified.lsn,
        timeline: verified.timeline,
        files: verified.files,
    };

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "verified {} (manifest v{}, pg {}, {} members, {} bytes, lsn {}, timeline {})",
            report.tar,
            report.manifest_version,
            report.pg_version,
            report.members_verified,
            report.total_bytes_verified,
            report.lsn,
            report.timeline,
        ));
    }
    Ok(Exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor::{Database, OpenOptions};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    impl Sink {
        fn text(&self) -> String {
            String::from_utf8(self.0.borrow().clone()).expect("utf8")
        }
    }

    #[test]
    fn parse_lsn_accepts_pg_and_integer_forms() {
        assert_eq!(parse_lsn_arg("0/1000000").expect("lsn"), 0x0100_0000);
        assert_eq!(parse_lsn_arg("1/2000028").expect("lsn"), 0x0000_0001_0200_0028);
        assert_eq!(parse_lsn_arg("0x200").expect("hex"), 0x200);
        assert_eq!(parse_lsn_arg("42").expect("dec"), 42);
        assert!(parse_lsn_arg("not/an/lsn").is_err());
        assert!(parse_lsn_arg("xyz").is_err());
    }

    #[test]
    fn pg_tar_export_and_verify_json_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("app.pga");
        let tar_path = dir.path().join("backup.tar");
        let db = Database::create(&db_path, OpenOptions::default()).expect("create");
        db.close().expect("close");
        drop(db);

        let (out, err) = (Sink::default(), Sink::default());
        let mut ctx = Ctx::with_sinks(true, Box::new(out.clone()), Box::new(err));
        let exit = run_export(
            &mut ctx,
            &PgTarExportArgs {
                file: db_path.clone(),
                out: tar_path.clone(),
                lsn: Some("1/2000028".to_string()),
                timeline: 3,
                force: false,
            },
        )
        .expect("export");
        assert_eq!(exit, Exit::OK);
        let export_json: serde_json::Value = serde_json::from_str(&out.text()).expect("json");
        assert_eq!(export_json["manifest_version"], 2);
        assert_eq!(export_json["lsn"], "1/2000028");
        assert_eq!(export_json["timeline"], 3);
        assert_eq!(export_json["files"].as_array().expect("files").len(), 3);

        // Overwrite protection without --force.
        let (out_dup, err_dup) = (Sink::default(), Sink::default());
        let mut ctx_dup = Ctx::with_sinks(false, Box::new(out_dup), Box::new(err_dup));
        let dup_err = run_export(
            &mut ctx_dup,
            &PgTarExportArgs {
                file: db_path,
                out: tar_path.clone(),
                lsn: None,
                timeline: 1,
                force: false,
            },
        )
        .expect_err("refuse overwrite");
        assert_eq!(dup_err.exit, Exit::EXISTS);

        // Verify roundtrip.
        let (vout, verr) = (Sink::default(), Sink::default());
        let mut vctx = Ctx::with_sinks(true, Box::new(vout.clone()), Box::new(verr));
        let vexit = run_verify(&mut vctx, &PgTarVerifyArgs { tar: tar_path.clone() }).expect("verify");
        assert_eq!(vexit, Exit::OK);
        let verify_json: serde_json::Value = serde_json::from_str(&vout.text()).expect("json");
        assert_eq!(verify_json["manifest_checksum_ok"], true);
        assert_eq!(verify_json["members_verified"], 3);
        assert_eq!(verify_json["pg_version"], "18");
        assert_eq!(verify_json["lsn"], "1/2000028");

        // Corrupt tar fails cleanly.
        let mut bytes = std::fs::read(&tar_path).expect("read tar");
        bytes[512] ^= 0xFF;
        std::fs::write(&tar_path, bytes).expect("write tar");
        let (bout, berr) = (Sink::default(), Sink::default());
        let mut bctx = Ctx::with_sinks(false, Box::new(bout), Box::new(berr));
        assert!(run_verify(&mut bctx, &PgTarVerifyArgs { tar: tar_path }).is_err());
    }
}
