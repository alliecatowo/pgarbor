//! `pgarbor branch apply`: carry a branch's row changes to the branch it was forked from.
use serde::Serialize;

use crate::cmd::branch::hints::explain;
use crate::cli::BranchApplyArgs;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths};

#[derive(Serialize)]
struct Report {
    branch: String,
    parent: String,
    applied: bool,
    dry_run: bool,
    conflicts: Vec<String>,
    inserted: u64,
    updated: u64,
    deleted: u64,
    sequences: u64,
}

pub fn apply(ctx: &mut Ctx, args: &BranchApplyArgs) -> CliResult<Exit> {
    let path = paths::resolve_db(None, args.db.db.as_deref())?;
    let db = open::open_database(&path, &open::OpenSpec::existing())?;
    let report = db.apply_branch(&args.name, args.dry_run).map_err(explain(&db))?;
    db.close().map_err(CliError::from)?;
    let exit = if report.conflicts.is_empty() { Exit::OK } else { Exit::REFUSED };

    if ctx.json {
        ctx.emit_json(&Report {
            branch: report.branch,
            parent: report.parent,
            applied: report.applied,
            dry_run: args.dry_run,
            conflicts: report.conflicts,
            inserted: report.inserted,
            updated: report.updated,
            deleted: report.deleted,
            sequences: report.sequences,
        })?;
        return Ok(exit);
    }
    if !report.conflicts.is_empty() {
        ctx.out_line(&format!("\"{}\" was not applied to \"{}\":", report.branch, report.parent));
        for conflict in &report.conflicts {
            ctx.out_line(&format!("  {conflict}"));
        }
        return Ok(exit);
    }
    let verb = if report.applied { "applied" } else { "would apply" };
    ctx.out_line(&format!(
        "{verb} \"{}\" to \"{}\": {} inserted, {} updated, {} deleted, {} sequences",
        report.branch, report.parent, report.inserted, report.updated, report.deleted, report.sequences
    ));
    Ok(exit)
}
