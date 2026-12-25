//! Short branch commands, run either on a database this process opens or, when `pgarbor serve`
//! holds the file, inside the serving process through its control socket.
//!
//! The command's arguments travel as a [`BranchOp`]; the serving process renders the output with the
//! same code and returns it, so both paths print the same text, errors and exit status.
use std::sync::{Arc, Mutex};

use pgarbor::Database;
use serde::{Deserialize, Serialize};

use crate::cli::{
    BranchCreateArgs, BranchDeleteArgs, BranchDiffArgs, BranchListArgs, BranchPurgeArgs, BranchRenameArgs, BranchRestoreArgs,
    BranchSetDefaultArgs, DbFlag,
};
use crate::cmd::branch::{apply, basic, diff, hints, snapshot};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{self, OpenSpec};
use crate::{control_client, paths, serve_registry};

/// One branch command. Confirmation prompts happen before it is built.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchOp {
    Create { name: String, from: Option<String>, snapshot: Option<String>, copy_snapshots: bool },
    List {
        all: bool,
        space: bool,
        #[serde(default)]
        tree: bool,
    },
    Diff { name: String, against: Option<String>, snapshot: Option<String> },
    Rename { old: String, new: String },
    Delete { name: String, force: bool, purge: bool },
    Restore { name_or_id: String, as_name: Option<String> },
    Purge,
    SetDefault { name: String },
    Apply { name: String, dry_run: bool },
    SnapshotCreate { branch: String, label: String },
    SnapshotList { branch: String },
    SnapshotDrop { branch: String, label: String },
}

impl BranchOp {
    /// The branch name this command takes away from its branch.
    pub(crate) fn removes_name(&self) -> Option<&str> {
        match self {
            BranchOp::Rename { old, .. } => Some(old),
            BranchOp::Delete { name, .. } => Some(name),
            _ => None,
        }
    }
}

/// A command as sent to the serving process.
#[derive(Debug, Serialize, Deserialize)]
pub struct Forwarded {
    pub(crate) op: BranchOp,
    json: bool,
    /// The database path as the caller spelled it (it appears in reports).
    path: String,
}

fn execute(ctx: &mut Ctx, db: &Database, path: &str, op: &BranchOp) -> CliResult<Exit> {
    let restoring = matches!(op, BranchOp::Restore { .. });
    dispatch(ctx, db, path, op).map_err(|e| hints::explain_branch_error(e, db, restoring))
}

fn dispatch(ctx: &mut Ctx, db: &Database, path: &str, op: &BranchOp) -> CliResult<Exit> {
    let flag = DbFlag::default;
    match op {
        BranchOp::Create { name, from, snapshot, copy_snapshots } => basic::create_on(ctx, db, &BranchCreateArgs {
            name: name.clone(), from: from.clone(), snapshot: snapshot.clone(), copy_snapshots: *copy_snapshots, at: None, open_to_roles: false, db: flag(),
        }),
        BranchOp::List { all, space, tree } => {
            basic::list_on(ctx, db, path, &BranchListArgs { all: *all, space: *space, tree: *tree, db: flag() })
        }
        BranchOp::Diff { name, against, snapshot } => diff::diff_on(ctx, db, &BranchDiffArgs {
            name: name.clone(), against: against.clone(), snapshot: snapshot.clone(), db: flag(),
        }),
        BranchOp::Rename { old, new } => {
            basic::rename_on(ctx, db, &BranchRenameArgs { old: old.clone(), new: new.clone(), db: flag() })
        }
        BranchOp::Delete { name, force, purge } => basic::delete_on(ctx, db, &BranchDeleteArgs {
            name: name.clone(), force: *force, purge: *purge, allow_default: false, yes: true, db: flag(),
        }),
        BranchOp::Restore { name_or_id, as_name } => basic::restore_on(ctx, db, &BranchRestoreArgs {
            name_or_id: name_or_id.clone(), as_name: as_name.clone(), db: flag(),
        }),
        BranchOp::Purge => basic::purge_on(ctx, db, &BranchPurgeArgs { yes: true, db: flag() }),
        BranchOp::SetDefault { name } => {
            basic::set_default_on(ctx, db, &BranchSetDefaultArgs { name: name.clone(), db: flag() })
        }
        BranchOp::Apply { name, dry_run } => apply::apply_on(ctx, db, name, *dry_run),
        BranchOp::SnapshotCreate { branch, label } => snapshot::create_on(ctx, db, branch, label),
        BranchOp::SnapshotList { branch } => snapshot::list_on(ctx, db, branch),
        BranchOp::SnapshotDrop { branch, label } => snapshot::drop_snapshot_on(ctx, db, branch, label),
    }
}

/// Run `op` against the database named by `db_flag`.
pub(crate) fn run(ctx: &mut Ctx, db_flag: &DbFlag, op: BranchOp) -> CliResult<Exit> {
    let path = paths::resolve_db(None, db_flag.db.as_deref())?;
    let shown = path.display().to_string();
    let spec = if matches!(op, BranchOp::Diff { .. }) { OpenSpec::read_only() } else { OpenSpec::existing() };
    let db = match open::open_database(&path, &spec) {
        Ok(db) => db,
        Err(locked) if locked.exit == Exit::LOCKED => {
            let Some(info) = serve_registry::read_info(&path)?.filter(|info| info.control.is_some()) else {
                return Err(locked);
            };
            let reply = control_client::run_branch(&info, &Forwarded { op, json: ctx.json, path: shown })?;
            let _ = ctx.out.write_all(reply.stdout.as_bytes());
            let _ = ctx.out.flush();
            let _ = ctx.err.write_all(reply.stderr.as_bytes());
            let _ = ctx.err.flush();
            return match reply.error {
                None => Ok(Exit(reply.exit)),
                Some(error) => Err(CliError {
                    exit: Exit(reply.exit),
                    message: error.message,
                    detail: error.detail,
                    hint: error.hint,
                    sqlstate: error.sqlstate,
                }),
            };
        }
        Err(other) => return Err(other),
    };
    let result = execute(ctx, &db, &shown, &op);
    let close_result = db.close().map_err(CliError::from);
    let value = result?;
    close_result?;
    Ok(value)
}

/// The serving process's answer to a forwarded command.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Reply {
    ok: bool,
    exit: u8,
    stdout: String,
    #[serde(default)]
    stderr: String,
    error: Option<ReplyError>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ReplyError {
    message: String,
    detail: Option<String>,
    hint: Option<String>,
    sqlstate: Option<String>,
}

pub(crate) fn reply(stdout: Vec<u8>, result: CliResult<Exit>) -> serde_json::Value {
    reply_with_stderr(stdout, Vec::new(), result)
}

fn reply_with_stderr(stdout: Vec<u8>, stderr: Vec<u8>, result: CliResult<Exit>) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    let reply = match result {
        Ok(exit) => Reply { ok: true, exit: exit.code(), stdout, stderr, error: None },
        Err(e) => Reply {
            ok: false,
            exit: e.exit.code(),
            stdout,
            stderr,
            error: Some(ReplyError { message: e.message, detail: e.detail, hint: e.hint, sqlstate: e.sqlstate }),
        },
    };
    serde_json::json!(reply)
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().map_err(|_| std::io::Error::other("output buffer poisoned"))?.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Server side: run a forwarded command on the served database.
pub(crate) fn serve(db: &Database, forwarded: &Forwarded) -> serde_json::Value {
    let out = Capture::default();
    let err = Capture::default();
    let mut ctx = Ctx::with_sinks(forwarded.json, Box::new(out.clone()), Box::new(err.clone()));
    let result = execute(&mut ctx, db, &forwarded.path, &forwarded.op);
    let stdout = out.0.lock().map(|bytes| bytes.clone()).unwrap_or_default();
    let stderr = err.0.lock().map(|bytes| bytes.clone()).unwrap_or_default();
    reply_with_stderr(stdout, stderr, result)
}
