//! `pgarbor run [--branch N | --ephemeral] [--from B] [--expires D] -- <cmd>...`:
//! run a command with `DATABASE_URL` pointing at an expiring branch (ephemeral: 24h, run: 7d).
use std::ffi::OsString;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pgarbor::Database;
use pgarbor_branches::options::{
    parse_duration_ms, BranchRef, CreateOptions, CreateSource, EPHEMERAL_EXPIRY_MS, RUN_EXPIRY_MS,
};
use pgarbor_common::BranchId;
use pgarbor_wire::{Server, ServerConfig};

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths, signals};

#[derive(Clone, Debug)]
pub struct RunSpec {
    pub branch: Option<String>,
    pub ephemeral: bool,
    pub from: Option<String>,
    pub expires: Option<String>,
    pub user: String,
    pub database: String,
    pub env_name: String,
    pub force_env: bool,
    pub db: DbFlag,
    pub command: Vec<OsString>,
}

struct Cleanup {
    server: Option<Server>,
    db: Option<Database>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            let _ = server.shutdown();
        }
        if let Some(db) = self.db.take() {
            let _ = db.close();
        }
    }
}

pub fn default_expiry_ms(ephemeral: bool) -> u64 {
    if ephemeral { EPHEMERAL_EXPIRY_MS } else { RUN_EXPIRY_MS }
}

pub fn resolve_expiry_ms(ephemeral: bool, expires_spec: Option<&str>) -> CliResult<u64> {
    match expires_spec {
        Some(spec) => parse_duration_ms(spec).map_err(CliError::from),
        None => Ok(default_expiry_ms(ephemeral)),
    }
}

pub fn run(ctx: &mut Ctx, spec: &RunSpec) -> CliResult<Exit> {
    if spec.branch.is_some() && spec.ephemeral {
        return Err(CliError::usage("specify at most one of --branch and --ephemeral"));
    }
    if spec.command.is_empty() {
        return Err(CliError::usage("pgarbor run requires a command after --"));
    }
    if std::env::var_os(&spec.env_name).is_some_and(|v| !v.is_empty()) && !spec.force_env {
        return Err(CliError::refused(format!("{} is already set; refusing to overwrite it", spec.env_name))
            .with_hint("pass --force-env to replace it"));
    }
    let ttl_ms = resolve_expiry_ms(spec.ephemeral, spec.expires.as_deref())?;
    let now = crate::humanize::now_unix_ms();
    let expires_at = now.saturating_add(ttl_ms);

    let db_path = paths::resolve_db(None, spec.db.db.as_deref())?;
    let db = open::open_database(&db_path, &open::OpenSpec::existing())?;
    let mut cleanup = Cleanup { server: None, db: Some(db.clone()) };

    // Sweep expired branches on writable open.
    let _ = db.engine().branches().sweep_expired(now, |_| false);

    let from_name = match &spec.from {
        Some(n) => n.clone(),
        None => db
            .list_branches(false)?
            .into_iter()
            .find(|b| b.is_default)
            .map(|b| b.name)
            .ok_or_else(|| CliError::usage("database has no default branch: pass --from"))?,
    };

    let (branch_name, branch_id): (String, BranchId) = if spec.ephemeral {
        let name = format!("ephemeral/{}-{now}", std::process::id());
        let rec = db
            .engine()
            .branches()
            .create(&name, &CreateSource::branch(&from_name), &CreateOptions::default())
            .map_err(CliError::from)?;
        db.engine()
            .branches()
            .set_expiry(&BranchRef::Id(rec.id), Some(expires_at), true)
            .map_err(CliError::from)?;
        (rec.name, rec.id)
    } else if let Some(name) = &spec.branch {
        let branches = db.list_branches(false)?;
        if let Some(existing) = branches.iter().find(|b| &b.name == name) {
            let id = BranchId::parse(&existing.id)
                .ok_or_else(|| CliError::internal(format!("branch \"{name}\" has a malformed id")))?;
            db.engine()
                .branches()
                .set_expiry(&BranchRef::Id(id), Some(expires_at), false)
                .map_err(CliError::from)?;
            (existing.name.clone(), id)
        } else {
            let rec = db
                .engine()
                .branches()
                .create(name, &CreateSource::branch(&from_name), &CreateOptions::default())
                .map_err(CliError::from)?;
            db.engine()
                .branches()
                .set_expiry(&BranchRef::Id(rec.id), Some(expires_at), false)
                .map_err(CliError::from)?;
            (rec.name, rec.id)
        }
    } else {
        let name = format!("run/{}-{now}", std::process::id());
        let rec = db
            .engine()
            .branches()
            .create(&name, &CreateSource::branch(&from_name), &CreateOptions::default())
            .map_err(CliError::from)?;
        db.engine()
            .branches()
            .set_expiry(&BranchRef::Id(rec.id), Some(expires_at), false)
            .map_err(CliError::from)?;
        (rec.name, rec.id)
    };

    let _ = db.engine().branches().record_connection(&branch_id, now);
    let config = ServerConfig::loopback(&branch_name).with_branch_id(branch_id);
    let server = Server::start(db.clone(), config).map_err(CliError::from)?;
    let url = server.url(&spec.user, &spec.database);
    cleanup.server = Some(server);

    if ctx.verbose > 0 {
        ctx.debug(&format!("running command on branch {branch_name} ({url})"));
    }
    let program = &spec.command[0];
    let mut command = Command::new(program);
    command.args(&spec.command[1..]);
    command.stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
    command.env(&spec.env_name, &url).env("PGARBOR_BRANCH", &branch_name).env("PGARBOR_URL", &url);
    signals::install().map_err(|e| CliError::failure(format!("could not install signal handlers: {e}")))?;

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let name = program.to_string_lossy();
            let err = match e.kind() {
                std::io::ErrorKind::NotFound => CliError::new(Exit::CMD_NOT_FOUND, format!("command not found: {name}")),
                std::io::ErrorKind::PermissionDenied => CliError::new(Exit::CANNOT_EXEC, format!("permission denied: {name}")),
                _ => CliError::failure(format!("could not execute {name}: {e}")),
            };
            drop(cleanup);
            return Err(err);
        }
    };
    let status = match wait_child(&mut child) {
        Ok(status) => status,
        Err(e) => {
            drop(cleanup);
            return Err(CliError::failure(format!("waiting for child process failed: {e}")));
        }
    };
    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        match status.code() {
            Some(c) => c.clamp(0, 255) as u8,
            None => Exit::from_signal(status.signal().unwrap_or(0)).code(),
        }
    };
    #[cfg(not(unix))]
    let code = status.code().unwrap_or(1).clamp(0, 255) as u8;

    drop(cleanup);
    Ok(Exit(code))
}

fn wait_child(child: &mut Child) -> std::io::Result<std::process::ExitStatus> {
    let mut forwarded = false;
    let mut kill_at = None;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if !forwarded && signals::shutdown_requested() {
            let sig = signals::last_signal();
            if sig != 0 {
                signals::send_signal(child.id(), sig);
            }
            forwarded = true;
            kill_at = Some(Instant::now() + Duration::from_secs(10));
        }
        if kill_at.is_some_and(|deadline| Instant::now() >= deadline) {
            child.kill()?;
            kill_at = None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_expiries_match_design() {
        assert_eq!(default_expiry_ms(true), 24 * 60 * 60 * 1000);
        assert_eq!(default_expiry_ms(false), 7 * 24 * 60 * 60 * 1000);
        assert_eq!(resolve_expiry_ms(true, Some("2h")).expect("2h"), 2 * 60 * 60 * 1000);
    }
}
