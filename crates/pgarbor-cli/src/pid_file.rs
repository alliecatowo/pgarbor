//! `postmaster.pid` (PostgreSQL `utils/init/miscinit.c`, `CreateLockFile` and `AddToDataDirLockFile`).
//!
//! A database is one file, so its lock file is `<db>.postmaster.pid` beside it; the server's sessions read
//! it as `postmaster.pid`. Lines: pid, data directory, start time (epoch seconds), port, first socket
//! directory, listen address, shared memory key (empty: there is no shared memory segment), status.
//! `serve` writes it before it listens and removes it at a clean stop. The database file's own lock is what
//! keeps a second server out; this file is stale when its process is gone.
use crate::ctx::CliError;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn path(db: &Path) -> PathBuf {
    pgarbor::server_lock_file(db)
}

pub struct PidFile {
    path: PathBuf,
    data_dir: String,
    started: u64,
}

/// What the lines of the file say besides the process and the directory.
#[derive(Default)]
pub struct Listening<'a> {
    pub port: u16,
    pub socket_dir: Option<&'a str>,
    pub host: &'a str,
}

impl PidFile {
    /// Take the lock file, replacing a stale one. An error is PostgreSQL's refusal to start.
    pub fn create(db: &Path, listening: &Listening<'_>) -> Result<PidFile, CliError> {
        let path = path(db);
        match std::fs::read_to_string(&path) {
            Ok(old) => check_stale(&path, &old)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(CliError::refused(format!("could not open lock file \"{}\": {e}", path.display()))),
        }
        let data_dir = std::fs::canonicalize(db)
            .ok()
            .and_then(|p| p.parent().map(|d| d.display().to_string()))
            .unwrap_or_default();
        let started = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let file = PidFile { path, data_dir, started };
        file.write(listening, "starting")?;
        Ok(file)
    }

    /// Rewrite the file with what the server now listens on.
    pub fn ready(&self, listening: &Listening<'_>) -> Result<(), CliError> {
        self.write(listening, "ready   ")
    }

    fn write(&self, l: &Listening<'_>, status: &str) -> Result<(), CliError> {
        let text = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n\n{status}\n",
            std::process::id(),
            self.data_dir,
            self.started,
            l.port,
            l.socket_dir.unwrap_or(""),
            l.host,
        );
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(&self.path)
            .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|()| f.sync_all()))
            .map_err(|e| CliError::refused(format!("could not write lock file \"{}\": {e}", self.path.display())))
    }

    pub fn remove(self) -> Result<(), CliError> {
        match std::fs::remove_file(&self.path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(CliError::refused(format!("could not remove lock file \"{}\": {e}", self.path.display())))
            }
            _ => Ok(()),
        }
    }
}

/// RAII wrapper around [`PidFile`] removing the lock file on drop unless removed explicitly.
pub struct PidFileGuard(Option<PidFile>);

impl PidFileGuard {
    pub fn create(db: &Path, listening: &Listening<'_>) -> Result<Self, CliError> {
        Ok(Self(Some(PidFile::create(db, listening)?)))
    }

    pub fn ready(&self, listening: &Listening<'_>) -> Result<(), CliError> {
        match self.0.as_ref() {
            Some(pf) => pf.ready(listening),
            None => Ok(()),
        }
    }

    pub fn remove(mut self) -> Result<(), CliError> {
        match self.0.take() {
            Some(pf) => pf.remove(),
            None => Ok(()),
        }
    }
}

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        if let Some(pf) = self.0.take() {
            let _ = pf.remove();
        }
    }
}

/// RAII guard for PostgreSQL `external_pid_file`, writing `"{pid}\n"` (mode `0o600` on Unix)
/// and removing the file on drop or explicit [`Self::remove`].
pub struct ExternalPidFileGuard(Option<PathBuf>);

fn normalize_pid_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|cwd| cwd.join(path)).unwrap_or_else(|_| path.to_path_buf())
    };
    if let Ok(canonical) = std::fs::canonicalize(&abs) {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name())
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    abs
}

impl ExternalPidFileGuard {
    pub fn create(path: impl Into<PathBuf>) -> Result<Self, CliError> {
        Self::create_inner(path.into(), None)
    }

    /// Create an `external_pid_file` guard after verifying it does not resolve to the same path
    /// as `postmaster_pid`.
    pub fn create_with_conflict_check(
        path: impl Into<PathBuf>,
        postmaster_pid: &Path,
    ) -> Result<Self, CliError> {
        Self::create_inner(path.into(), Some(postmaster_pid))
    }

    fn create_inner(path: PathBuf, postmaster_pid: Option<&Path>) -> Result<Self, CliError> {
        if path.as_os_str().is_empty() {
            return Err(CliError::refused("external_pid_file must not be empty"));
        }
        let norm = normalize_pid_path(&path);
        if let Some(pm) = postmaster_pid
            && norm == normalize_pid_path(pm)
        {
            return Err(CliError::refused(format!(
                "external_pid_file \"{}\" conflicts with lock file \"{}\"",
                path.display(),
                pm.display()
            )));
        }
        let mut options = std::fs::OpenOptions::new();
        // Do not truncate before tightening permissions on a pre-existing file.
        options.write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let existed = path.symlink_metadata().is_ok();
        let text = format!("{}\n", std::process::id());
        let mut f = options.open(&path).map_err(|e| {
            CliError::refused(format!("could not write external_pid_file \"{}\": {e}", path.display()))
        })?;
        let write_res = (|| -> std::io::Result<()> {
            let meta = f.metadata()?;
            if !meta.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "external_pid_file must be a regular file",
                ));
            }
            #[cfg(unix)]
            if let Some(pm) = postmaster_pid
                && let Ok(pm_meta) = std::fs::metadata(pm)
            {
                use std::os::unix::fs::MetadataExt as _;
                if meta.dev() == pm_meta.dev() && meta.ino() == pm_meta.ino() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("external_pid_file conflicts with lock file \"{}\"", pm.display()),
                    ));
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            f.set_len(0)?;
            f.write_all(text.as_bytes()).and_then(|()| f.sync_all())
        })();
        if let Err(e) = write_res {
            if !existed {
                let _ = std::fs::remove_file(&norm);
            }
            return Err(CliError::refused(format!(
                "could not write external_pid_file \"{}\": {e}",
                path.display()
            )));
        }
        Ok(Self(Some(norm)))
    }

    pub fn remove(mut self) -> Result<(), CliError> {
        match self.0.take() {
            Some(path) => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(CliError::refused(format!(
                    "could not remove external_pid_file \"{}\": {e}",
                    path.display()
                ))),
                _ => Ok(()),
            },
            None => Ok(()),
        }
    }
}

impl Drop for ExternalPidFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `CreateLockFile` on an existing file: it may be replaced unless it names another live process.
fn check_stale(path: &Path, old: &str) -> Result<(), CliError> {
    let shown = path.display();
    if old.is_empty() {
        return Err(CliError::refused(format!(
            "lock file \"{shown}\" is empty\nHINT:  Either another server is starting, or the lock file is the remnant of a previous server startup crash."
        )));
    }
    let pid = old.lines().next().and_then(|l| l.trim().parse::<i64>().ok()).map(i64::unsigned_abs);
    let Some(pid) = pid.and_then(|p| u32::try_from(p).ok()).filter(|p| *p != 0) else {
        return Err(CliError::refused(format!("bogus data in lock file \"{shown}\"")));
    };
    #[cfg(unix)]
    let parent = std::os::unix::process::parent_id();
    #[cfg(not(unix))]
    let parent = 0;
    // A process of another user cannot be signalled, and cannot be this database's server.
    if pid != std::process::id() && pid != parent && crate::signals::send_signal(pid, 0) {
        return Err(CliError::refused(format!(
            "lock file \"{shown}\" already exists\nHINT:  Is another postmaster (PID {pid}) running?"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_lock_file_is_replaced_and_a_live_one_refused() {
        let dir = tempfile::tempdir().expect("dir");
        let db = dir.path().join("a.pga");
        let here = Listening { port: 5, socket_dir: None, host: "127.0.0.1" };
        std::fs::write(path(&db), "999999999\n").expect("stale");
        let file = PidFile::create(&db, &here).expect("stale is replaced");
        file.ready(&here).expect("ready");
        let text = std::fs::read_to_string(path(&db)).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 8);
        assert_eq!((lines[0], lines[3], lines[7]), (std::process::id().to_string().as_str(), "5", "ready   "));
        file.remove().expect("removed");
        assert!(!path(&db).exists());
        for bad in ["", "x\n"] {
            std::fs::write(path(&db), bad).expect("write");
            assert!(PidFile::create(&db, &here).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn external_pid_file_guard_writes_pid_and_removes() {
        let dir = tempfile::tempdir().expect("dir");
        let pid_path = dir.path().join("external.pid");
        let guard = ExternalPidFileGuard::create(&pid_path).expect("create");
        let text = std::fs::read_to_string(&pid_path).expect("read");
        assert_eq!(text, format!("{}\n", std::process::id()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&pid_path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        guard.remove().expect("remove");
        assert!(!pid_path.exists());

        let pid_path2 = dir.path().join("external-drop.pid");
        {
            let _guard = ExternalPidFileGuard::create(&pid_path2).expect("create2");
            assert!(pid_path2.exists());
        }
        assert!(!pid_path2.exists());
        assert!(ExternalPidFileGuard::create("").is_err());
    }

    #[test]
    fn external_pid_file_refuses_postmaster_conflict_and_tightens_existing_mode() {
        let dir = tempfile::tempdir().expect("dir");
        let db = dir.path().join("a.pga");
        let pm = path(&db);
        std::fs::write(&pm, "12345\n").expect("write pm");

        let err = ExternalPidFileGuard::create_with_conflict_check(&pm, &pm)
            .err()
            .expect("direct conflict must fail");
        assert!(err.message.contains("conflicts with lock file"), "{}", err.message);

        // Non-normalized relative path through `..` still resolves to postmaster.pid.
        let nested = dir.path().join("sub");
        std::fs::create_dir(&nested).expect("mkdir");
        let via_dotdot = nested.join("..").join(pm.file_name().expect("file name"));
        let err = ExternalPidFileGuard::create_with_conflict_check(&via_dotdot, &pm)
            .err()
            .expect("dotdot conflict must fail");
        assert!(err.message.contains("conflicts with lock file"), "{}", err.message);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let link = dir.path().join("pm-link.pid");
            std::os::unix::fs::symlink(&pm, &link).expect("symlink");
            assert!(ExternalPidFileGuard::create_with_conflict_check(&link, &pm).is_err());

            let ext = dir.path().join("existing.pid");
            std::fs::write(&ext, "stale-content-longer-than-pid\n").expect("write existing");
            std::fs::set_permissions(&ext, std::fs::Permissions::from_mode(0o644)).expect("chmod 644");
            let guard = ExternalPidFileGuard::create_with_conflict_check(&ext, &pm).expect("create");
            let mode = std::fs::metadata(&ext).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            assert_eq!(std::fs::read_to_string(&ext).expect("read"), format!("{}\n", std::process::id()));
            guard.remove().expect("remove");
        }
    }
}
