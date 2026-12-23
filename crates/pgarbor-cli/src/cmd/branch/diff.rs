//! `pgarbor branch diff`: schema changes of a branch since its fork point, another branch or a snapshot.
use pgarbor::{render_diff, Database, DiffBase};
use pgarbor_branches::BranchRef;

use crate::cmd::branch::hints::explain_branch_error;
use crate::cli::BranchDiffArgs;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::reports::BranchDiffReport;
use crate::branch_ops::{self, BranchOp};

pub fn diff(ctx: &mut Ctx, args: &BranchDiffArgs) -> CliResult<Exit> {
    branch_ops::run(ctx, &args.db, BranchOp::Diff { name: args.name.clone(), against: args.against.clone(), snapshot: args.snapshot.clone() })
}

pub(crate) fn diff_on(ctx: &mut Ctx, db: &Database, args: &BranchDiffArgs) -> CliResult<Exit> {
    let (base, label) = match (&args.against, &args.snapshot) {
        (Some(other), _) => (DiffBase::Branch(BranchRef::name(other.clone())), format!("branch \"{other}\"")),
        (None, Some(snap)) => (DiffBase::Snapshot(snap.clone()), format!("snapshot \"{snap}\"")),
        (None, None) => (DiffBase::ForkPoint, "the fork point".to_string()),
    };
    let diff = db.diff_branch(&args.name, &base).map_err(|error| {
        let no_fork = base == DiffBase::ForkPoint && error.sqlstate == pgarbor::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
        let mut cli = CliError::from(error);
        if no_fork {
            cli.hint = Some("pass --against BRANCH or --snapshot LABEL to choose what to compare with".to_string());
        }
        explain_branch_error(cli, &db, false)
    })?;

    if ctx.json {
        ctx.emit_json(&BranchDiffReport {
            branch: diff.branch,
            against: args.against.clone(),
            snapshot: args.snapshot.clone(),
            base_seq: diff.base_seq,
            head_seq: diff.head_seq,
            schema: diff.schema,
        })?;
        return Ok(Exit::OK);
    }
    ctx.out_line(&format!(
        "schema of \"{}\" (commit {}) compared with {label} (commit {})",
        diff.branch, diff.head_seq, diff.base_seq
    ));
    if diff.schema.is_empty() {
        ctx.out_line("no schema changes");
    } else {
        for line in render_diff(&diff.schema).lines() {
            ctx.out_line(&crate::style::diff_line(ctx.color_out, line));
        }
    }
    Ok(Exit::OK)
}
