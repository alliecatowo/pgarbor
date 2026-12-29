//! `pgarbor branch ...` dispatch and shared helpers. Frozen index, not leased (fully implemented).
//!
//! While `pgarbor serve` holds the file, create, list, rename, set-default, delete, restore, purge, apply and
//! the snapshot commands run inside the serving process ([`crate::branch_ops`]), and `branch exec`
//! gets a listener from it. The other subcommands still need the file and fail with exit 4.
//! `--json` output types are in `reports.rs`.
use pgarbor::BranchInfo;
use pgarbor_branches::BranchSpace;

use crate::cli::{BranchCommand, SnapshotCommand};
use crate::cmd::serve::{run_serve, ServeParams};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::paths;
use crate::reports::{BranchRow, BranchSpaceRow};

pub mod basic;
pub mod detach_export;
pub mod dx;
pub mod apply;
pub mod diff;
pub mod exec;
pub mod hints;
pub mod link;
pub mod merge;
pub mod reset_compare;
pub mod snapshot;
pub mod tree;
pub mod url;

/// Route a `branch` subcommand.
pub fn run(ctx: &mut Ctx, cmd: &BranchCommand) -> CliResult<Exit> {
    dispatch(ctx, cmd).map_err(|error| served_next_step(error, cmd))
}

/// A command that the serving process does not run for us needs the file to itself. The shared open
/// error suggests `branch exec`, which is no way to run these, so say what is.
fn served_next_step(mut error: CliError, cmd: &BranchCommand) -> CliError {
    let owns_file = matches!(
        cmd,
        BranchCommand::Link(_)
            | BranchCommand::Resolve(_)
            | BranchCommand::Reset(_)
            | BranchCommand::Compare(_)
            | BranchCommand::Merge(_)
            | BranchCommand::Apply(_)
            | BranchCommand::ReleaseFork(_)
            | BranchCommand::Detach(_)
            | BranchCommand::Export(_)
            | BranchCommand::Protect(_)
            | BranchCommand::Unprotect(_)
            | BranchCommand::Sweep(_)
            | BranchCommand::ForGit(_)
    );
    if owns_file && error.exit == Exit::LOCKED && error.message.starts_with("database file ") {
        error.hint = Some("stop the process that has the file open, then run this command again".to_string());
    }
    error
}

fn dispatch(ctx: &mut Ctx, cmd: &BranchCommand) -> CliResult<Exit> {
    match cmd {
        BranchCommand::Create(a) => basic::create(ctx, a),
        BranchCommand::List(a) => basic::list(ctx, a),
        BranchCommand::Link(a) => link::link(ctx, a),
        BranchCommand::Resolve(a) => link::resolve(ctx, a),
        BranchCommand::Exec(a) => exec::run(ctx, a),
        BranchCommand::Serve(a) => {
            let target = paths::resolve_branch_target(a.branch.as_deref(), &a.target)?;
            run_serve(ctx, ServeParams { target, opts: a.opts.clone() })
        }
        BranchCommand::Rename(a) => basic::rename(ctx, a),
        BranchCommand::Delete(a) => basic::delete(ctx, a),
        BranchCommand::Reset(a) => reset_compare::reset(ctx, a),
        BranchCommand::Compare(a) => reset_compare::compare(ctx, a),
        BranchCommand::Diff(a) => diff::diff(ctx, a),
        BranchCommand::Merge(a) => merge::run(ctx, a),
        BranchCommand::Apply(a) => apply::apply(ctx, a),
        BranchCommand::ReleaseFork(a) => reset_compare::release_fork(ctx, a),
        BranchCommand::Detach(a) => detach_export::detach(ctx, a),
        BranchCommand::Export(a) => detach_export::export(ctx, a),
        BranchCommand::Snapshot(s) => match s {
            SnapshotCommand::Create { branch, label, db } => snapshot::create(ctx, branch, label, db),
            SnapshotCommand::List { branch, db } => snapshot::list(ctx, branch, db),
            SnapshotCommand::Drop { branch, label, db } => snapshot::drop_snapshot(ctx, branch, label, db),
        },
        BranchCommand::Restore(a) => basic::restore(ctx, a),
        BranchCommand::Purge(a) => basic::purge(ctx, a),
        BranchCommand::SetDefault(a) => basic::set_default(ctx, a),
        BranchCommand::Protect(a) => dx::set_protected(ctx, &a.db, &a.name, true),
        BranchCommand::Unprotect(a) => dx::set_protected(ctx, &a.db, &a.name, false),
        BranchCommand::Sweep(a) => dx::sweep(ctx, &a.db, a.now),
        BranchCommand::Url(a) => url::run(ctx, &a.name, &a.db, &a.user, &a.database, &a.host),
        BranchCommand::ForGit(a) => dx::for_git(ctx, a),
    }
}

/// `BranchInfo` (+ optional space) -> JSON/table row.
pub fn row_from_info(info: &BranchInfo, space: Option<&BranchSpace>) -> BranchRow {
    BranchRow {
        name: info.name.clone(),
        id: info.id.clone(),
        parent: info.parent.clone(),
        is_default: info.is_default,
        state: if info.deleted { "deleted".to_string() } else { "active".to_string() },
        created_unix_ms: info.created_unix_ms,
        updated_unix_ms: info.updated_unix_ms,
        head_seq: info.head_seq,
        snapshots: info.snapshots.clone(),
        space: space.map(|s| BranchSpaceRow {
            pages: s.pages,
            exclusive_pages: s.exclusive_pages,
            bytes: s.bytes,
            exclusive_bytes: s.exclusive_bytes,
        }),
        served: None,
    }
}
