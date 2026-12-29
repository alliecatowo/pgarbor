//! `pgarbor git-hook <install|uninstall|status>`: manage a worktree-safe `post-checkout` git hook
//! that runs `pgarbor branch for-git --create --quiet` on branch switches.
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

use crate::cli::GitHookCommand;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

const BLOCK_START: &str = "# >>> pgarbor-git-hook >>>";
const BLOCK_END: &str = "# <<< pgarbor-git-hook <<<";

#[derive(Debug, Clone, Serialize)]
struct HookReport {
    action: &'static str,
    hook_path: String,
    installed: bool,
    changed: bool,
    dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    executable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    db: Option<String>,
    message: String,
}

pub fn run(ctx: &mut Ctx, cmd: &GitHookCommand) -> CliResult<Exit> {
    let cwd = std::env::current_dir().map_err(|e| CliError::io("could not determine current directory", &e))?;
    let report = match cmd {
        GitHookCommand::Install { db, dry_run } => install_in(&cwd, db.as_deref(), *dry_run)?,
        GitHookCommand::Uninstall { dry_run } => uninstall_in(&cwd, *dry_run)?,
        GitHookCommand::Status => status_in(&cwd)?,
    };
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&report.message);
    }
    Ok(Exit::OK)
}

/// Resolve `hooks/post-checkout` via `git rev-parse --git-path` so git worktrees work properly.
fn resolve_hook_path(cwd: &Path) -> CliResult<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-path", "hooks/post-checkout"])
        .current_dir(cwd)
        .output()
        .map_err(|e| CliError::io("failed to run git", &e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            "not inside a git repository".to_string()
        } else {
            stderr
        };
        return Err(CliError::failure(format!("could not locate git post-checkout hook: {detail}")));
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        return Err(CliError::failure("git rev-parse --git-path returned an empty path"));
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(cwd.join(path))
    }
}

fn shell_single_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn render_block(db: Option<&Path>) -> String {
    let mut cmd = "pgarbor branch for-git --create --quiet".to_string();
    if let Some(db_path) = db {
        let text = db_path.to_string_lossy();
        cmd.push_str(" --db ");
        cmd.push_str(&shell_single_quote(&text));
    }
    format!(
        "{BLOCK_START}\nif [ \"$3\" = \"1\" ] && command -v pgarbor >/dev/null 2>&1; then\n    {cmd} || true\nfi\n{BLOCK_END}"
    )
}

fn find_block_range(content: &str) -> Option<(usize, usize)> {
    let start = content.find(BLOCK_START)?;
    let after_start = start + BLOCK_START.len();
    let rel_end = content[after_start..].find(BLOCK_END)?;
    let end = after_start + rel_end + BLOCK_END.len();
    Some((start, end))
}

fn apply_install(existing: Option<&str>, block: &str) -> String {
    match existing {
        None => format!("#!/bin/sh\n\n{block}\n"),
        Some(text) if text.trim().is_empty() => format!("#!/bin/sh\n\n{block}\n"),
        Some(text) => {
            if let Some((start, end)) = find_block_range(text) {
                let mut out = String::with_capacity(text.len() + block.len());
                out.push_str(&text[..start]);
                out.push_str(block);
                out.push_str(&text[end..]);
                out
            } else {
                let mut out = String::from(text);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                if !out.ends_with("\n\n") {
                    out.push('\n');
                }
                out.push_str(block);
                out.push('\n');
                out
            }
        }
    }
}

fn apply_uninstall(existing: &str) -> Option<String> {
    let (start, end) = find_block_range(existing)?;
    let mut prefix = &existing[..start];
    let mut suffix = &existing[end..];
    // Strip the single trailing newline belonging to the block end marker.
    if let Some(rest) = suffix.strip_prefix("\r\n") {
        suffix = rest;
    } else if let Some(rest) = suffix.strip_prefix('\n') {
        suffix = rest;
    }
    // Strip the separator blank line inserted immediately before the block.
    if let Some(rest) = prefix.strip_suffix("\n\n") {
        prefix = &prefix[..rest.len() + 1];
    } else if let Some(rest) = prefix.strip_suffix("\r\n\r\n") {
        prefix = &prefix[..rest.len() + 2];
    }
    let mut out = String::with_capacity(prefix.len() + suffix.len());
    out.push_str(prefix);
    out.push_str(suffix);
    Some(out)
}

fn extract_db_from_content(content: &str) -> Option<String> {
    let (start, end) = find_block_range(content)?;
    let block = &content[start..end];
    let marker = " --db ";
    let idx = block.find(marker)?;
    let rest = block[idx + marker.len()..].trim_start();
    if let Some(after_quote) = rest.strip_prefix('\'') {
        let mut out = String::new();
        let bytes = after_quote.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i..].starts_with(b"'\\''") {
                out.push('\'');
                i += 4;
            } else if bytes[i] == b'\'' {
                return Some(out);
            } else {
                let ch = after_quote[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        None
    } else {
        rest.split_whitespace().next().map(str::to_string)
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.exists()
    }
}

fn set_executable(path: &Path) -> CliResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(path, perms)
            .map_err(|e| CliError::io(&format!("could not chmod 0755 {}", path.display()), &e))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn install_in(cwd: &Path, db: Option<&Path>, dry_run: bool) -> CliResult<HookReport> {
    let hook_path = resolve_hook_path(cwd)?;
    let existing = match std::fs::read_to_string(&hook_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(CliError::io(&format!("could not read {}", hook_path.display()), &e)),
    };
    let block = render_block(db);
    let updated = apply_install(existing.as_deref(), &block);
    let already_exec = hook_path.exists() && is_executable(&hook_path);
    let content_changed = existing.as_deref() != Some(updated.as_str());
    let changed = content_changed || !already_exec;

    if !dry_run && changed {
        if let Some(parent) = hook_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| CliError::io(&format!("could not create {}", parent.display()), &e))?;
        }
        std::fs::write(&hook_path, updated.as_bytes())
            .map_err(|e| CliError::io(&format!("could not write {}", hook_path.display()), &e))?;
        set_executable(&hook_path)?;
    }

    let message = if dry_run {
        if changed {
            format!("would install pgarbor post-checkout hook at {}", hook_path.display())
        } else {
            format!("pgarbor post-checkout hook already up to date at {}", hook_path.display())
        }
    } else if changed {
        format!("installed pgarbor post-checkout hook at {}", hook_path.display())
    } else {
        format!("pgarbor post-checkout hook already up to date at {}", hook_path.display())
    };

    Ok(HookReport {
        action: "install",
        hook_path: hook_path.display().to_string(),
        installed: true,
        changed,
        dry_run,
        executable: Some(if dry_run { already_exec } else { true }),
        db: db.map(|p| p.display().to_string()),
        message,
    })
}

fn uninstall_in(cwd: &Path, dry_run: bool) -> CliResult<HookReport> {
    let hook_path = resolve_hook_path(cwd)?;
    let existing = match std::fs::read_to_string(&hook_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(HookReport {
                action: "uninstall",
                hook_path: hook_path.display().to_string(),
                installed: false,
                changed: false,
                dry_run,
                executable: None,
                db: None,
                message: format!("pgarbor post-checkout hook is not installed at {}", hook_path.display()),
            });
        }
        Err(e) => return Err(CliError::io(&format!("could not read {}", hook_path.display()), &e)),
    };

    let Some(updated) = apply_uninstall(&existing) else {
        return Ok(HookReport {
            action: "uninstall",
            hook_path: hook_path.display().to_string(),
            installed: false,
            changed: false,
            dry_run,
            executable: Some(is_executable(&hook_path)),
            db: None,
            message: format!("pgarbor post-checkout hook is not installed at {}", hook_path.display()),
        });
    };

    let remove_file = updated.trim().is_empty();
    if !dry_run {
        if remove_file {
            std::fs::remove_file(&hook_path)
                .map_err(|e| CliError::io(&format!("could not remove {}", hook_path.display()), &e))?;
        } else {
            std::fs::write(&hook_path, updated.as_bytes())
                .map_err(|e| CliError::io(&format!("could not write {}", hook_path.display()), &e))?;
        }
    }

    let message = if dry_run {
        format!("would uninstall pgarbor post-checkout hook from {}", hook_path.display())
    } else {
        format!("uninstalled pgarbor post-checkout hook from {}", hook_path.display())
    };
    Ok(HookReport {
        action: "uninstall",
        hook_path: hook_path.display().to_string(),
        installed: false,
        changed: true,
        dry_run,
        executable: if remove_file { None } else { Some(is_executable(&hook_path)) },
        db: None,
        message,
    })
}

fn status_in(cwd: &Path) -> CliResult<HookReport> {
    let hook_path = resolve_hook_path(cwd)?;
    let (installed, executable, db) = match std::fs::read_to_string(&hook_path) {
        Ok(text) => {
            let has_block = find_block_range(&text).is_some();
            let exec = is_executable(&hook_path);
            let db = if has_block { extract_db_from_content(&text) } else { None };
            (has_block, Some(exec), db)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, None, None),
        Err(e) => return Err(CliError::io(&format!("could not read {}", hook_path.display()), &e)),
    };
    let message = if installed {
        match &db {
            Some(path) => format!("pgarbor post-checkout hook installed at {} (db: {path})", hook_path.display()),
            None => format!("pgarbor post-checkout hook installed at {}", hook_path.display()),
        }
    } else {
        format!("pgarbor post-checkout hook not installed at {}", hook_path.display())
    };
    Ok(HookReport {
        action: "status",
        hook_path: hook_path.display().to_string(),
        installed,
        changed: false,
        dry_run: false,
        executable,
        db,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_temp_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .expect("git init");
        assert!(status.success(), "git init failed");
        dir
    }

    #[test]
    fn install_fresh_idempotent_status_and_uninstall() {
        let repo = init_temp_repo();
        let before = status_in(repo.path()).expect("status before");
        assert!(!before.installed);

        let dry = install_in(repo.path(), Some(Path::new("app.pga")), true).expect("dry-run install");
        assert!(dry.dry_run && dry.changed);
        assert!(!Path::new(&dry.hook_path).exists());

        let first = install_in(repo.path(), Some(Path::new("app.pga")), false).expect("install");
        assert!(first.installed && first.changed);
        let hook_path = PathBuf::from(&first.hook_path);
        let content = std::fs::read_to_string(&hook_path).expect("read hook");
        assert!(content.starts_with("#!/bin/sh\n"));
        assert!(content.contains(BLOCK_START));
        assert!(content.contains(BLOCK_END));
        assert!(content.contains("\"$3\" = \"1\""));
        assert!(content.contains("pgarbor branch for-git --create --quiet --db 'app.pga'"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&hook_path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }

        // Idempotent reinstall.
        let second = install_in(repo.path(), Some(Path::new("app.pga")), false).expect("reinstall");
        assert!(!second.changed);
        let content2 = std::fs::read_to_string(&hook_path).expect("read hook again");
        assert_eq!(content, content2);
        assert_eq!(content2.matches(BLOCK_START).count(), 1);

        let st = status_in(repo.path()).expect("status installed");
        assert!(st.installed);
        assert_eq!(st.db.as_deref(), Some("app.pga"));
        assert_eq!(st.executable, Some(true));

        let un = uninstall_in(repo.path(), false).expect("uninstall");
        assert!(!un.installed && un.changed);
        let after_uninstall = status_in(repo.path()).expect("status after uninstall");
        assert!(!after_uninstall.installed);
    }

    #[test]
    fn install_and_uninstall_preserve_existing_user_hook() {
        let repo = init_temp_repo();
        let hook_path = resolve_hook_path(repo.path()).expect("hook path");
        std::fs::create_dir_all(hook_path.parent().expect("parent")).expect("mkdir");
        let user_hook = "#!/bin/sh\necho user-hook \"$1\" \"$2\" \"$3\"\n";
        std::fs::write(&hook_path, user_hook).expect("write user hook");

        let res = install_in(repo.path(), None, false).expect("install over user hook");
        assert!(res.installed && res.changed);
        let combined = std::fs::read_to_string(&hook_path).expect("read combined");
        assert!(combined.starts_with(user_hook));
        assert!(combined.contains(BLOCK_START));
        assert!(!combined.contains("--db"));

        // Update with a --db path containing a single quote.
        let updated = install_in(repo.path(), Some(Path::new("my's/app.pga")), false).expect("update db");
        assert!(updated.changed);
        let st = status_in(repo.path()).expect("status updated");
        assert_eq!(st.db.as_deref(), Some("my's/app.pga"));

        // Uninstall restores the user hook verbatim.
        let un = uninstall_in(repo.path(), false).expect("uninstall");
        assert!(un.changed);
        let restored = std::fs::read_to_string(&hook_path).expect("read restored");
        assert_eq!(restored, user_hook);
    }
}
