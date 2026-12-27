//! `pgarbor promote [FILE] [--data FILE]`: transition a stopped standby `.pga` file cleanly into
//! a writable primary, bumping writer ID and writer epoch so a stale primary cannot silently rejoin.
use std::path::PathBuf;

use clap::Args;
use pgarbor::VerifyLevel;
use pgarbor_wire::replication_stream::{hex16, promote_file};

use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

#[derive(Args, Debug, Clone)]
pub struct PromoteArgs {
    /// Standby `.pga` database file.
    pub file: Option<PathBuf>,
    /// Standby `.pga` database file (alias for positional FILE).
    #[arg(long, value_name = "FILE")]
    pub data: Option<PathBuf>,
    /// Alias matching other commands (`--db FILE`).
    #[arg(long = "db", value_name = "FILE")]
    pub db: Option<PathBuf>,
    /// Skip root verification before promotion.
    #[arg(long)]
    pub no_verify: bool,
}

pub fn run(ctx: &mut Ctx, args: &PromoteArgs) -> CliResult<Exit> {
    let candidates: Vec<&PathBuf> = [args.file.as_ref(), args.data.as_ref(), args.db.as_ref()]
        .into_iter()
        .flatten()
        .collect();
    if candidates.len() >= 2 && candidates.windows(2).any(|w| w[0] != w[1]) {
        return Err(CliError::usage("conflicting database file paths passed to promote"));
    }
    let path = candidates
        .first()
        .map(|p| (*p).clone())
        .ok_or_else(|| CliError::usage("no standby database specified"))?;
    crate::open::require_exists(&path)?;

    let verify = if args.no_verify { VerifyLevel::None } else { VerifyLevel::Roots };
    let report = promote_file(&path, verify).map_err(CliError::from)?;
    if ctx.json {
        ctx.emit_json(&serde_json::json!({
            "path": path.display().to_string(),
            "old_writer_id": hex16(&report.old_writer_id),
            "new_writer_id": hex16(&report.new_writer_id),
            "old_writer_epoch": report.old_writer_epoch,
            "new_writer_epoch": report.new_writer_epoch,
            "page_generation": report.page_generation,
            "commit_seq": report.commit_seq,
            "history_entries_imported": report.history_entries_imported,
        }))?;
    } else {
        ctx.out_line(&format!(
            "promoted {}: writer {} -> {}, epoch {} -> {}, commit {}, imported {} history entries",
            path.display(),
            hex16(&report.old_writer_id),
            hex16(&report.new_writer_id),
            report.old_writer_epoch,
            report.new_writer_epoch,
            report.commit_seq,
            report.history_entries_imported,
        ));
    }
    Ok(Exit::OK)
}
