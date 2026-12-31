// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Docker `/docker-entrypoint-initdb.d` and `POSTGRES_INITDB_ARGS` helpers extracted from
//! `postgres_front.rs`.
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

use crate::ctx::{CliError, CliResult};
#[cfg(not(target_arch = "wasm32"))]
use crate::exit::Exit;

/// Split `POSTGRES_INITDB_ARGS` into argv tokens without invoking a shell.
pub fn split_initdb_args(raw: &str) -> CliResult<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = raw.chars();
    let mut in_token = false;
    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                let mut closed = false;
                for qc in chars.by_ref() {
                    if qc == '\'' {
                        closed = true;
                        break;
                    }
                    cur.push(qc);
                }
                if !closed {
                    return Err(CliError::usage("unterminated single quote in POSTGRES_INITDB_ARGS"));
                }
            }
            '"' => {
                in_token = true;
                let mut closed = false;
                while let Some(qc) = chars.next() {
                    if qc == '"' { closed = true; break; }
                    if qc == '\\' {
                        cur.push(chars.next().ok_or_else(|| CliError::usage("unterminated escape in POSTGRES_INITDB_ARGS"))?);
                    } else { cur.push(qc); }
                }
                if !closed {
                    return Err(CliError::usage("unterminated double quote in POSTGRES_INITDB_ARGS"));
                }
            }
            other => {
                in_token = true;
                cur.push(other);
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    Ok(out)
}

/// Environment passed to `*.sql` and executable `*.sh` scripts in `/docker-entrypoint-initdb.d`.
#[cfg(not(target_arch = "wasm32"))]
pub struct InitdbScriptCtx<'a> {
    pub initdb_d: &'a Path,
    pub user: &'a str,
    pub database: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub password: Option<&'a str>,
    pub data_dir: &'a Path,
}

/// Run init scripts inside `initdb_d` in lexicographical order (official Docker behavior).
/// Returns the number of scripts executed.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_initdb_d_scripts(
    db: &pgarbor::Database,
    ctx: &InitdbScriptCtx<'_>,
    log: &mut dyn FnMut(&str),
) -> CliResult<usize> {
    let InitdbScriptCtx { initdb_d, user, database, host, port, password, data_dir } = *ctx;
    if !initdb_d.is_dir() {
        return Ok(0);
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(initdb_d)
        .map_err(|e| CliError::io(&format!("could not read \"{}\"", initdb_d.display()), &e))?
    {
        let entry = entry.map_err(|e| CliError::io("read initdb.d entry", &e))?;
        let p = entry.path();
        if p.is_file() {
            paths.push(p);
        }
    }
    paths.sort();

    let mut count = 0usize;
    for path in paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.extension().is_some_and(|e| e == "sql") {
            log(&format!("LOG:  running init script {}", path.display()));
            let sql = std::fs::read_to_string(&path)
                .map_err(|e| CliError::io(&format!("could not read \"{}\"", path.display()), &e))?;
            let items = crate::sql_script::split_script(&sql)?;
            let mut session = db.connect(
                None,
                pgarbor::SessionOptions {
                    user: user.to_string(),
                    database: database.to_string(),
                    ..Default::default()
                },
            )?;
            for item in items {
                if item.kind == crate::sql_script::ItemKind::Statement {
                    let q = crate::sql_script::query_text(&item.text);
                    if !q.trim().is_empty() && q.trim() != ";" {
                        session.simple_query(&q)?;
                    }
                }
            }
            session.close();
            count += 1;
        } else if name.ends_with(".sql.gz") || name.ends_with(".sql.xz") || name.ends_with(".sql.zst") {
            return Err(CliError::from(pgarbor_common::PgError::unimplemented(
                "INITDB-COMPRESSED",
                format!("compressed init script \"{name}\" in {}", initdb_d.display()),
            )));
        } else if path.extension().is_some_and(|e| e == "sh") {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&path)
                    .map_err(|e| CliError::io(&format!("could not stat \"{}\"", path.display()), &e))?
                    .permissions()
                    .mode();
                if mode & 0o111 == 0 {
                    log(&format!(
                        "LOG:  skipping non-executable shell script {} (PGArbor does not source scripts in-process)",
                        path.display()
                    ));
                    continue;
                }
                log(&format!("LOG:  executing init script {}", path.display()));
                let mut cmd = std::process::Command::new("/bin/sh");
                cmd.arg(&path)
                    .env("PGHOST", host)
                    .env("PGPORT", port.to_string())
                    .env("PGUSER", user)
                    .env("PGDATABASE", database)
                    .env("PGDATA", data_dir);
                if let Some(pw) = password {
                    cmd.env("PGPASSWORD", pw);
                }
                let status = cmd.status().map_err(|e| {
                    CliError::io(&format!("could not execute \"{}\"", path.display()), &e)
                })?;
                if !status.success() {
                    return Err(CliError::new(
                        Exit::FAILURE,
                        format!("init script \"{}\" failed with status {status}", path.display()),
                    ));
                }
                count += 1;
            }
            #[cfg(not(unix))]
            {
                log(&format!("LOG:  skipping shell init script {} on non-unix target", path.display()));
            }
        } else {
            log(&format!("LOG:  ignoring {}", path.display()));
        }
    }
    Ok(count)
}

#[cfg(not(target_arch = "wasm32"))]
fn has_shell_init_scripts(initdb_d: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(initdb_d) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        p.is_file() && p.extension().is_some_and(|e| e == "sh")
    })
}

/// Run `/docker-entrypoint-initdb.d/*` scripts, starting a temporary loopback listener first when
/// any `*.sh` script is present (matching the official `postgres:18` docker-entrypoint behavior).
#[cfg(not(target_arch = "wasm32"))]
pub fn run_first_start_initdb_d(
    db: &pgarbor::Database,
    ctx: &InitdbScriptCtx<'_>,
    default_branch: &str,
    default_branch_id: pgarbor_common::BranchId,
    log: &mut dyn FnMut(&str),
) -> CliResult<usize> {
    if !has_shell_init_scripts(ctx.initdb_d) {
        return run_initdb_d_scripts(db, ctx, log);
    }
    let mut temp_cfg = pgarbor_wire::ServerConfig::loopback(default_branch).with_branch_id(default_branch_id);
    temp_cfg.listen = vec![pgarbor_wire::ListenAddr::Tcp { host: "127.0.0.1".to_string(), port: 0 }];
    temp_cfg.allow_nonloopback = false;
    temp_cfg.auth = if ctx.password.is_some() {
        pgarbor_wire::AuthPolicy::ScramSha256
    } else {
        pgarbor_wire::AuthPolicy::Trust
    };
    let temp_server = pgarbor_wire::Server::start(db.clone(), temp_cfg)?;
    let bound_port = match temp_server.tcp_addr() {
        Some(addr) => addr.port(),
        None => {
            let _ = temp_server.shutdown();
            return Err(CliError::internal("temporary initdb listener has no TCP address"));
        }
    };
    let bound_ctx = InitdbScriptCtx { host: "127.0.0.1", port: bound_port, ..*ctx };
    let run_res = run_initdb_d_scripts(db, &bound_ctx, log);
    let stop_res = temp_server.shutdown().map_err(CliError::from);
    let count = run_res?;
    stop_res?;
    Ok(count)
}
