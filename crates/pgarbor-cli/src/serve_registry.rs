//! Discovery file of a serving process (lease CLI-23). Purpose: the `.pga` is exclusively locked by
//! the process that opened it (ADR-004), so other `pgarbor` invocations (`status`, `branch exec`,
//! lock-error diagnostics) need a way to find the owner and talk to it.
//!
//! ## Files (next to the database)
//! * `<db>.serve.json` - [`crate::reports::ServeInfo`] as pretty JSON, `format = "pgarbor-serve/1"`.
//!   Written atomically (write `<db>.serve.json.tmp`, `fsync`, `rename`) by `serve` after the listener
//!   is up; rewritten whenever listeners change (on-demand listeners) or a branch is renamed; removed on clean shutdown.
//! * `<db>.serve.sock` - control socket (unix only, see `control.rs`). If the path would exceed
//!   100 bytes use `<temp_dir>/pgarbor-<16 hex of DefaultHasher(db absolute path)>.sock`.
//!
//! ## Liveness (stale files are normal after SIGKILL)
//! [`read_info`] returns `Some` only if: the file parses, `format` matches, `pid` is alive
//! (`signals::send_signal(pid, 0)`; EPERM counts as not alive: same-user assumption, documented), and
//! `db_path` canonicalizes to the same file as `db`. Otherwise it returns `None`; a stale file
//! (dead pid) is best-effort removed.
use std::path::{Path, PathBuf};

use crate::ctx::CliError;
use crate::reports::ServeInfo;

pub const INFO_FORMAT: &str = "pgarbor-serve/1";

/// `<db>.serve.json`.
pub fn info_path(db: &Path) -> PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push(".serve.json");
    PathBuf::from(s)
}

/// Max Unix socket path length in bytes (conservative across macOS/BSD `sun_path` = 104).
#[cfg(unix)]
const MAX_SOCKET_PATH_BYTES: usize = 100;

/// `<db>.serve.sock`, or a fallback socket inside a `0700` per-user runtime dir when the sibling
/// path exceeds [`MAX_SOCKET_PATH_BYTES`].
pub fn control_socket_path(db: &Path) -> PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push(".serve.sock");
    let direct = PathBuf::from(s);
    if path_byte_len(&direct) <= MAX_SOCKET_PATH_BYTES_PORTABLE {
        return direct;
    }
    fallback_control_socket_path(db)
}

#[cfg(unix)]
const MAX_SOCKET_PATH_BYTES_PORTABLE: usize = MAX_SOCKET_PATH_BYTES;
#[cfg(not(unix))]
const MAX_SOCKET_PATH_BYTES_PORTABLE: usize = 100;

fn path_byte_len(path: &Path) -> usize {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        path.as_os_str().as_bytes().len()
    }
    #[cfg(not(unix))]
    {
        path.as_os_str().len()
    }
}

/// True when `control_socket_path(db)` uses the per-user private fallback directory rather than
/// the sibling `<db>.serve.sock` path.
pub fn is_fallback_socket_path(db: &Path, socket_path: &Path) -> bool {
    let mut s = db.as_os_str().to_os_string();
    s.push(".serve.sock");
    PathBuf::from(s) != socket_path
}

fn db_path_hash(db: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let abs = std::fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    let mut h = std::collections::hash_map::DefaultHasher::new();
    abs.hash(&mut h);
    h.finish()
}

/// Current effective user ID.
#[cfg(unix)]
pub fn current_euid() -> u32 {
    // SAFETY: `geteuid` is thread-safe and has no preconditions.
    unsafe { libc::geteuid() }
}

/// True when the connected Unix-socket peer runs under the current effective UID.
#[cfg(unix)]
pub fn peer_uid_matches_self(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::unix::io::AsRawFd as _;
    let fd = stream.as_raw_fd();
    let self_uid = current_euid();
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `fd` is a valid connected Unix socket and `cred`/`len` point to writable locals.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        rc == 0 && len == std::mem::size_of::<libc::ucred>() as libc::socklen_t && cred.uid == self_uid
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    {
        let mut euid: libc::uid_t = u32::MAX;
        let mut egid: libc::gid_t = u32::MAX;
        // SAFETY: `fd` is a valid connected Unix socket and `euid`/`egid` point to writable locals.
        let rc = unsafe { libc::getpeereid(fd, &mut euid, &mut egid) };
        rc == 0 && euid == self_uid
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    {
        let _ = (fd, self_uid);
        true
    }
}

fn fallback_control_socket_path(db: &Path) -> PathBuf {
    let hash = db_path_hash(db);
    let file_name = format!("pgarbor-{hash:016x}.sock");
    #[cfg(unix)]
    {
        let uid = current_euid();
        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            let candidate_dir = PathBuf::from(xdg).join("pgarbor");
            let candidate = candidate_dir.join(&file_name);
            if path_byte_len(&candidate) <= MAX_SOCKET_PATH_BYTES && is_safe_xdg_runtime_parent(&candidate_dir, uid) {
                return candidate;
            }
        }
        let tmp_dir = std::env::temp_dir().join(format!("pgarbor-{uid}"));
        let candidate = tmp_dir.join(&file_name);
        if path_byte_len(&candidate) <= MAX_SOCKET_PATH_BYTES {
            return candidate;
        }
        let short_name = format!("p-{hash:016x}.sock");
        let tmp_short = PathBuf::from(format!("/tmp/pgarbor-{uid}")).join(&short_name);
        if path_byte_len(&tmp_short) <= MAX_SOCKET_PATH_BYTES {
            return tmp_short;
        }
        PathBuf::from(format!("/tmp/pg-{uid}")).join(format!("{hash:08x}.s"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join(file_name)
    }
}

#[cfg(unix)]
fn is_safe_xdg_runtime_parent(dir: &Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Some(parent) = dir.parent() else { return false };
    match std::fs::symlink_metadata(parent) {
        Ok(meta) => meta.file_type().is_dir() && meta.uid() == uid && (meta.mode() & 0o077 == 0),
        Err(_) => false,
    }
}

/// Ensure a per-user fallback control socket directory exists, is not a symlink, is owned by the
/// current user, and has mode `0700`.
#[cfg(unix)]
pub fn ensure_private_runtime_dir(dir: &Path) -> Result<(), CliError> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
    let uid = current_euid();
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(CliError::refused(format!(
                    "control socket directory \"{}\" is not a real directory",
                    dir.display()
                )));
            }
            if meta.uid() != uid {
                return Err(CliError::refused(format!(
                    "control socket directory \"{}\" is owned by uid {}, expected {uid}",
                    dir.display(),
                    meta.uid()
                )));
            }
            if meta.mode() & 0o077 != 0 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| CliError::io("secure control socket directory", &e))?;
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(dir)
                .map_err(|err| CliError::io("create control socket directory", &err))?;
            let meta = std::fs::symlink_metadata(dir)
                .map_err(|err| CliError::io("inspect control socket directory", &err))?;
            if !meta.file_type().is_dir() || meta.uid() != uid {
                return Err(CliError::refused(format!(
                    "control socket directory \"{}\" failed ownership check",
                    dir.display()
                )));
            }
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|err| CliError::io("secure control socket directory", &err))?;
            Ok(())
        }
        Err(e) => Err(CliError::io("inspect control socket directory", &e)),
    }
}

/// Remove `path` only if it is a Unix-domain socket (never unlink regular files or symlinks).
#[cfg(unix)]
pub fn remove_socket_if_socket(path: &Path) -> Result<(), CliError> {
    use std::os::unix::fs::FileTypeExt as _;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(CliError::io("could not inspect control socket", &e)),
    };
    if !meta.file_type().is_socket() {
        return Err(CliError::refused(format!(
            "refusing to unlink non-socket path \"{}\"",
            path.display()
        )));
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CliError::io("could not remove control socket", &e)),
    }
}

#[cfg(not(unix))]
pub fn remove_socket_if_socket(path: &Path) -> Result<(), CliError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CliError::io("could not remove control socket", &e)),
    }
}

/// Atomically write the info file (module docs).
pub fn write_info(db: &Path, info: &ServeInfo) -> Result<(), CliError> {
    let path = info_path(db);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    let bytes = serde_json::to_vec_pretty(info)
        .map_err(|e| CliError::internal(format!("could not serialize serve info: {e}")))?;
    let mut file = std::fs::File::create(&tmp)
        .map_err(|e| CliError::io("could not create serve info temporary file", &e))?;
    use std::io::Write;
    file.write_all(&bytes).map_err(|e| CliError::io("could not write serve info", &e))?;
    file.sync_all().map_err(|e| CliError::io("could not sync serve info", &e))?;
    drop(file);
    std::fs::rename(&tmp, &path).map_err(|e| CliError::io("could not replace serve info", &e))
}

/// Read and validate (liveness, identity) the info file; `None` when absent or stale.
pub fn read_info(db: &Path) -> Result<Option<ServeInfo>, CliError> {
    let path = info_path(db);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(CliError::io("could not read serve info", &e)),
    };
    let info: ServeInfo = match serde_json::from_slice(&bytes) {
        Ok(info) => info,
        Err(_) => return Ok(None),
    };
    if info.format != INFO_FORMAT {
        return Ok(None);
    }
    if !process_alive(info.pid) {
        // Stale records are expected after an unclean process exit. Cleanup is best effort.
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    }
    let requested = match std::fs::canonicalize(db) {
        Ok(path) => path,
        Err(_) => return Ok(None),
    };
    let recorded = match std::fs::canonicalize(&info.db_path) {
        Ok(path) => path,
        Err(_) => return Ok(None),
    };
    if requested != recorded {
        return Ok(None);
    }
    Ok(Some(info))
}

/// Remove the info file and the control socket file (best effort, ignores `NotFound`).
pub fn remove_info(db: &Path) -> Result<(), CliError> {
    let info = info_path(db);
    match std::fs::remove_file(info) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(CliError::io("could not remove serve registry file", &e)),
    }
    remove_socket_if_socket(&control_socket_path(db))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reports::{ControlEndpoint, ListenerInfo};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db(label: &str) -> PathBuf {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        std::env::temp_dir().join(format!("pgarbor-serve-registry-{label}-{}-{stamp}.pga", std::process::id()))
    }

    fn sample(path: &Path) -> ServeInfo {
        ServeInfo {
            format: INFO_FORMAT.to_owned(),
            pid: std::process::id(),
            db_path: std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().into_owned(),
            db_uuid: "test-db".to_owned(),
            started_unix_ms: 1,
            listeners: vec![ListenerInfo { branch: "main".into(), branch_id: None, host: "127.0.0.1".into(), port: 5432, socket_dir: None, on_demand: false }],
            control: Some(ControlEndpoint { unix_path: "/tmp/test.sock".into() }),
            branch_routing: false,
            auto_branch: false,
        }
    }

    #[test]
    fn info_round_trip() {
        let db = temp_db("roundtrip");
        std::fs::write(&db, b"").expect("create test database path");
        let info = sample(&db);
        write_info(&db, &info).expect("write serve info");
        assert_eq!(read_info(&db).expect("read serve info"), Some(info));
        remove_info(&db).expect("remove serve info");
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn dead_pid_is_removed() {
        let db = temp_db("stale");
        std::fs::write(&db, b"").expect("create test database path");
        let mut info = sample(&db);
        info.pid = u32::MAX - 1;
        write_info(&db, &info).expect("write stale serve info");
        assert_eq!(read_info(&db).expect("read stale serve info"), None);
        assert!(!info_path(&db).exists());
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn wrong_format_is_absent() {
        let db = temp_db("format");
        std::fs::write(&db, b"").expect("create test database path");
        let mut info = sample(&db);
        info.format = "wrong".into();
        write_info(&db, &info).expect("write serve info");
        assert_eq!(read_info(&db).expect("read serve info"), None);
        remove_info(&db).expect("remove serve info");
        let _ = std::fs::remove_file(db);
    }

    #[cfg(unix)]
    #[test]
    fn fallback_socket_uses_private_per_user_dir_and_stays_short() {
        let deep = PathBuf::from("/").join("very_long_directory_segment/".repeat(6)).join("db.pga");
        let sock = control_socket_path(&deep);
        assert!(is_fallback_socket_path(&deep, &sock));
        assert!(path_byte_len(&sock) <= MAX_SOCKET_PATH_BYTES, "{}", sock.display());
        let parent = sock.parent().expect("parent dir");
        // Must not be directly in bare /tmp or temp_dir.
        assert_ne!(parent, Path::new("/tmp"));
        assert_ne!(parent, std::env::temp_dir().as_path());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_runtime_dir_enforces_mode_and_rejects_symlinks() {
        use std::os::unix::fs::{symlink, MetadataExt as _, PermissionsExt as _};
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("runtime");
        std::fs::create_dir(&dir).expect("create");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        ensure_private_runtime_dir(&dir).expect("secure dir");
        let meta = std::fs::symlink_metadata(&dir).expect("meta");
        assert_eq!(meta.mode() & 0o777, 0o700);

        let link = tmp.path().join("link");
        symlink(&dir, &link).expect("symlink");
        assert!(ensure_private_runtime_dir(&link).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn remove_socket_if_socket_refuses_non_sockets() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().expect("tempdir");
        let reg = tmp.path().join("regular.sock");
        std::fs::write(&reg, b"keep").expect("write");
        assert!(remove_socket_if_socket(&reg).is_err());
        assert_eq!(std::fs::read(&reg).expect("still present"), b"keep");

        let link = tmp.path().join("link.sock");
        symlink(&reg, &link).expect("symlink");
        assert!(remove_socket_if_socket(&link).is_err());
        assert!(std::fs::symlink_metadata(&link).is_ok());

        let sock = tmp.path().join("real.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        drop(listener);
        remove_socket_if_socket(&sock).expect("unlink socket");
        assert!(!sock.exists());
    }
}

/// Is `pid` a live process (`kill(pid, 0)`)?
pub fn process_alive(pid: u32) -> bool {
    crate::signals::send_signal(pid, 0)
}
