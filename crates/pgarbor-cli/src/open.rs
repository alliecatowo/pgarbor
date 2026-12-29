//! Opening database files with CLI-quality errors (lease CLI-03). RFC 001 sections 5.2, 8.
//!
//! * [`open_database`]: `Database::open` (or `open_or_create`/`create` per [`OpenSpec`]) with
//!   `OpenOptions { read_only, sync: SyncMode::Full, verify, .. }`.
//!   - missing file (58P01) -> exit 5 `database file "<path>" does not exist`, hint `create it with:
//!     pgarbor init <path>`;
//!   - not a PGArbor file / unsupported version (XX001 from `not_a_database` / `unsupported_version`) ->
//!     exit 3 with the storage message (must contain the word `corrupt` or `not a PGArbor database`;
//!     `CliError::from(PgError)` adds `corrupt` when missing);
//!   - lock held by another process (55006) -> exit 4 `database file "<path>" is in use by another
//!     process`, enriched from `serve_registry::read_info(path)` when a live `pgarbor serve` owns it:
//!     `... in use by pgarbor serve (pid N, branch B on 127.0.0.1:P)` plus hint `use pgarbor branch
//!     exec to reach other branches of a served database, or stop the server`;
//!   - read-only violation 25006 -> exit 7.
//! * [`open_container_readonly`]: raw `pgarbor_storage::Container::open` read-only without any catalog
//!   bootstrap, for `status`/`inspect`/`verify`/`doctor` which must work on files the SQL layer cannot
//!   open. A shared-lock failure falls back to `Err` with the same exit-4 enrichment.
//! * [`require_exists`]: stat the path; missing -> exit 5 as above (used before commands that must not
//!   create files).
use pgarbor_common::{PgError, SqlState};
use std::path::Path;

use pgarbor::Database;
use pgarbor_storage::{Container, EncryptionKey, VerifyLevel, ENCRYPTION_KEY_LEN};

use crate::ctx::{CliError, CliResult};

const AT_REST_PASSPHRASE_SALT: &[u8] = b"pgarbor-at-rest-v1";

std::thread_local! {
    static ACTIVE_ENCRYPTION_KEY: std::cell::RefCell<Option<EncryptionKey>> = const { std::cell::RefCell::new(None) };
}

/// RAII guard that restores the previous thread-local encryption key on drop.
pub struct ActiveKeyGuard {
    prev: Option<EncryptionKey>,
}

impl Drop for ActiveKeyGuard {
    fn drop(&mut self) {
        ACTIVE_ENCRYPTION_KEY.with(|cell| {
            *cell.borrow_mut() = self.prev.take();
        });
    }
}

/// Install `key` as the active encryption key for the current thread until the returned guard drops.
pub fn enter_encryption_key(key: Option<EncryptionKey>) -> ActiveKeyGuard {
    let prev = ACTIVE_ENCRYPTION_KEY.with(|cell| std::mem::replace(&mut *cell.borrow_mut(), key));
    ActiveKeyGuard { prev }
}

/// Clone the currently active thread-local encryption key, if any.
pub fn active_encryption_key() -> Option<EncryptionKey> {
    ACTIVE_ENCRYPTION_KEY.with(|cell| cell.borrow().clone())
}

pub(crate) fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, exclusively borrowed, aligned pointer to one `u8`.
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn parse_key_hex(hex: &str, source_desc: &str) -> CliResult<EncryptionKey> {
    if hex.len() != ENCRYPTION_KEY_LEN * 2 {
        return Err(CliError::usage(format!(
            "{source_desc}: hex encryption key must be exactly {} hex characters",
            ENCRYPTION_KEY_LEN * 2
        )));
    }
    let mut raw = [0u8; ENCRYPTION_KEY_LEN];
    let bytes = hex.as_bytes();
    for (i, dst) in raw.iter_mut().enumerate() {
        let hi = (bytes[i * 2] as char).to_digit(16);
        let lo = (bytes[i * 2 + 1] as char).to_digit(16);
        match (hi, lo) {
            (Some(h), Some(l)) => *dst = ((h << 4) | l) as u8,
            _ => {
                zeroize_bytes(&mut raw);
                return Err(CliError::usage(format!(
                    "{source_desc}: invalid hexadecimal character in encryption key"
                )));
            }
        }
    }
    let key = EncryptionKey::from_raw(raw);
    zeroize_bytes(&mut raw);
    Ok(key)
}

fn parse_key_text(text: &str, source_desc: &str) -> CliResult<EncryptionKey> {
    let trimmed_nl = text.trim_end_matches(&['\r', '\n'][..]);
    if let Some(secret) = trimmed_nl.strip_prefix("passphrase:") {
        if secret.is_empty() {
            return Err(CliError::usage(format!(
                "{source_desc}: passphrase after 'passphrase:' must not be empty"
            )));
        }
        return EncryptionKey::from_passphrase_default(secret.as_bytes(), AT_REST_PASSPHRASE_SALT)
            .map_err(|e| CliError::usage(format!("{source_desc}: {e}")));
    }
    let hex = trimmed_nl.trim();
    let hex = hex.strip_prefix("hex:").unwrap_or(hex);
    parse_key_hex(hex, source_desc)
}

/// Load a 256-bit encryption key from `--key-env` or `--key-file`.
pub fn load_encryption_key(key_env: Option<&str>, key_file: Option<&Path>) -> CliResult<Option<EncryptionKey>> {
    match (key_env, key_file) {
        (Some(_), Some(_)) => Err(CliError::usage("cannot specify both --key-env and --key-file")),
        (None, None) => Ok(None),
        (Some(var_name), None) => {
            let value = std::env::var(var_name).map_err(|e| {
                CliError::usage(format!("could not read encryption key from environment variable \"{var_name}\": {e}"))
            })?;
            let desc = format!("environment variable \"{var_name}\"");
            let result = parse_key_text(&value, &desc);
            let mut raw_bytes = value.into_bytes();
            zeroize_bytes(&mut raw_bytes);
            result.map(Some)
        }
        (None, Some(path)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(path)
                    .map_err(|e| CliError::io(&format!("could not inspect key file \"{}\"", path.display()), &e))?
                    .permissions()
                    .mode();
                if mode & 0o077 != 0 {
                    return Err(CliError::usage(format!(
                        "key file \"{}\" has overly permissive mode {:o}; expected permissions with no group/other access (chmod 600)",
                        path.display(),
                        mode & 0o777
                    )));
                }
            }
            let mut bytes = std::fs::read(path)
                .map_err(|e| CliError::io(&format!("could not read key file \"{}\"", path.display()), &e))?;
            // Check explicit text prefixes BEFORE the raw 32-byte branch so a 32-byte
            // `passphrase:...` or `hex:...` file is never misparsed as raw key bytes.
            if bytes.len() == ENCRYPTION_KEY_LEN
                && !bytes.starts_with(b"passphrase:")
                && !bytes.starts_with(b"hex:")
            {
                let mut raw = [0u8; ENCRYPTION_KEY_LEN];
                raw.copy_from_slice(&bytes);
                zeroize_bytes(&mut bytes);
                let key = EncryptionKey::from_raw(raw);
                zeroize_bytes(&mut raw);
                return Ok(Some(key));
            }
            let desc = format!("key file \"{}\"", path.display());
            let result = match std::str::from_utf8(&bytes) {
                Ok(text) => parse_key_text(text, &desc),
                Err(_) => Err(CliError::usage(format!(
                    "{desc}: expected {ENCRYPTION_KEY_LEN} raw bytes, 64 hex chars (optional 'hex:'), or 'passphrase:<text>'"
                ))),
            };
            zeroize_bytes(&mut bytes);
            result.map(Some)
        }
    }
}

/// How to open.
// CONTRACT
#[derive(Clone, Debug)]
pub struct OpenSpec {
    pub read_only: bool,
    /// Create the file when missing (`import --create`).
    pub create: bool,
    /// Verification level performed at open.
    pub verify: VerifyLevel,
    /// Name of the first branch when creating.
    pub initial_branch: String,
    /// Page size when creating.
    pub page_size: Option<u32>,
    /// `max_prepared_transactions`.
    pub max_prepared_transactions: usize,
    /// Server settings given with `-c`.
    pub settings: Vec<(String, String)>,
}

impl OpenSpec {
    /// Writable open of an existing database, `VerifyLevel::Roots`.
    pub fn existing() -> OpenSpec {
        OpenSpec { read_only: false, create: false, verify: VerifyLevel::Roots, initial_branch: "main".to_string(), page_size: None, max_prepared_transactions: 0, settings: Vec::new() }
    }
    pub fn read_only() -> OpenSpec {
        OpenSpec { read_only: true, ..OpenSpec::existing() }
    }
}

/// Open through the embedded API (module docs).
pub fn open_database(path: &Path, spec: &OpenSpec) -> CliResult<Database> {
    let opts = pgarbor::OpenOptions {
        read_only: spec.read_only,
        verify: spec.verify,
        page_size: spec.page_size.unwrap_or(8192),
        initial_branch: spec.initial_branch.clone(),
        max_prepared_transactions: spec.max_prepared_transactions,
        settings: spec.settings.clone(),
        encryption_key: active_encryption_key(),
        ..pgarbor::OpenOptions::default()
    };
    let result = if spec.create {
        if spec.read_only { Database::open(path, opts) } else { Database::open_or_create(path, opts) }
    } else {
        Database::open(path, opts)
    };
    result.map_err(|err| cli_open_error(path, err))
}

/// Raw read-only container open (module docs).
pub fn open_container_readonly(path: &Path, verify: VerifyLevel) -> CliResult<Container> {
    let opts = pgarbor_storage::container::options::OpenOptions {
        read_only: true,
        verify,
        ..pgarbor_storage::container::options::OpenOptions::default()
    };
    let res = if let Some(key) = active_encryption_key() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let vfs = std::sync::Arc::new(pgarbor_storage::EncryptedVfs::new(pgarbor_storage::OsVfs, key));
            Container::open_with(vfs, path, &opts)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = key;
            Container::open(path, &opts)
        }
    } else {
        Container::open(path, &opts)
    };
    res.map_err(|err| cli_open_error(path, err))
}

/// Fail with exit 5 when `path` does not exist.
pub fn require_exists(path: &Path) -> CliResult<()> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(missing_file(path)),
        Err(err) => Err(CliError::io(&format!("could not access database file \"{}\"", path.display()), &err)),
    }
}

fn missing_file(path: &Path) -> CliError {
    let create = format!("create it with: pgarbor init {}", path.display());
    // On a terminal, a file of the same directory that is nearly this name is offered first.
    let hint = match crate::suggest::stderr_extras().then(|| nearby_database(path)).flatten() {
        Some(near) => format!("did you mean \"{}\"? Or create this file with: pgarbor init {}", near.display(), path.display()),
        None => create,
    };
    CliError::not_found(format!("database file \"{}\" does not exist", path.display())).with_hint(hint)
}

/// The `.pga` file in the directory of `path` whose name is closest to the name of `path`.
fn nearby_database(path: &Path) -> Option<std::path::PathBuf> {
    let name = path.file_name()?.to_str()?;
    let typed = if name.ends_with(".pga") { name.to_string() } else { format!("{name}.pga") };
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|candidate| candidate.ends_with(".pga"))
        .collect();
    // The name without its `.pga` suffix, typed alone, is the file that exists.
    if names.contains(&typed) {
        return Some(path.with_file_name(typed));
    }
    crate::suggest::closest(&typed, &names).map(|near| path.with_file_name(near))
}

fn cli_open_error(path: &Path, err: PgError) -> CliError {
    if err.sqlstate == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE && err.message.contains("micro-WAL") {
        return CliError::from(err).with_hint(
            "open the database writable (without --read-only) to replay and checkpoint pending micro-WAL frames",
        );
    }
    if err.sqlstate == SqlState::OBJECT_IN_USE {
        let mut cli = CliError::from(err);
        cli.message = format!("database file \"{}\" is in use by another process", path.display());
        cli.hint = Some("Close the other PGArbor process, or connect to it through its server.".to_string());
        if let Ok(Some(info)) = crate::serve_registry::read_info(path)
            && let Some(listener) = info.listeners.first()
        {
            cli.message = format!(
                "database file \"{}\" is in use by pgarbor serve (pid {}, branch {} on {}:{})",
                path.display(), info.pid, listener.branch, listener.host, listener.port
            );
            cli.hint = Some("use pgarbor branch exec to reach other branches of a served database, or stop the server".to_string());
        }
        return cli;
    }
    if err.sqlstate == SqlState::UNDEFINED_FILE {
        return missing_file(path);
    }
    CliError::from(err)
}

/// Outcome of inspecting a `<path>.wal` micro-WAL sidecar against an open container.
pub(crate) enum WalSidecarStatus {
    Absent,
    Clean { wal_path: std::path::PathBuf, ring_meta: Option<pgarbor_storage::wal::WalRingMeta> },
    PendingFrames {
        wal_path: std::path::PathBuf,
        frames: usize,
        valid_bytes: u64,
        file_bytes: u64,
        ring_meta: Option<pgarbor_storage::wal::WalRingMeta>,
    },
    TruncatedTail {
        wal_path: std::path::PathBuf,
        reason: String,
        ring_meta: Option<pgarbor_storage::wal::WalRingMeta>,
    },
    Error { wal_path: std::path::PathBuf, message: String },
}

fn read_container_page_generation(container: &Container) -> pgarbor_common::Result<u64> {
    use pgarbor_common::KvRead as _;
    let snap = container.snapshot();
    let dir = snap.directory();
    let id_gen = pgarbor_branches::directory::file_identity(&dir)?.map_or(0, |r| r.page_generation);
    let bkp_gen = pgarbor_storage::backup::read_source_identity(&snap)?.map_or(0, |s| s.page_generation);
    let repl_gen = match dir.get(b"Mpage_generation")? {
        Some(b) => u64::from_le_bytes(
            <[u8; 8]>::try_from(b.as_slice())
                .map_err(|_| PgError::corruption("malformed Mpage_generation"))?,
        ),
        None => 0,
    };
    Ok(id_gen.max(bkp_gen).max(repl_gen))
}

/// Minimal read-only [`pgarbor_storage::FileIo`] wrapper for `O_NOFOLLOW`-opened sidecar files.
#[derive(Debug)]
struct ReadOnlyWalFile(std::fs::File);

impl pgarbor_storage::FileIo for ReadOnlyWalFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_at(&self.0, buf, offset)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::FileExt::seek_read(&self.0, buf, offset)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (offset, buf);
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "positional I/O unsupported on this target",
            ))
        }
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "file opened read-only"))
    }

    fn sync_data(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "file opened read-only"))
    }

    fn sync_all(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "file opened read-only"))
    }

    fn len(&self) -> std::io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }

    fn set_len(&self, _len: u64) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "file opened read-only"))
    }

    fn try_lock(&self, _mode: pgarbor_storage::LockMode) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "locking unsupported"))
    }

    fn unlock(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "locking unsupported"))
    }
}

#[derive(Debug)]
enum WalOpenError {
    NotRegular,
    Open(std::io::Error),
    Inspect(std::io::Error),
}

#[cfg(unix)]
pub(crate) fn is_symlink_open_error(err: &std::io::Error) -> bool {
    match err.raw_os_error() {
        Some(libc::ELOOP) => true,
        #[cfg(any(
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        Some(libc::EMLINK) => true,
        #[cfg(target_os = "netbsd")]
        Some(libc::EFTYPE) => true,
        _ => false,
    }
}

#[cfg(windows)]
fn is_disk_file_handle(file: &std::fs::File) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    const FILE_TYPE_DISK: u32 = 0x0001;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileType(h_file: *mut core::ffi::c_void) -> u32;
    }
    // SAFETY: `as_raw_handle()` returns a live HANDLE owned by `file` for the duration of this call.
    unsafe { GetFileType(file.as_raw_handle()) == FILE_TYPE_DISK }
}

/// Return true when `file` refers to a regular disk file (not a reparse point, pipe, or device).
pub(crate) fn is_regular_disk_file(file: &std::fs::File) -> std::io::Result<bool> {
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Ok(false);
        }
        Ok(meta.is_file() && is_disk_file_handle(file))
    }
    #[cfg(not(windows))]
    {
        Ok(meta.is_file())
    }
}

/// Safely open `wal_path` read-only without following symlinks or accepting non-regular files.
fn open_wal_readonly(wal_path: &Path) -> Result<Option<std::fs::File>, WalOpenError> {
    #[cfg(not(any(unix, windows)))]
    {
        let meta = match std::fs::symlink_metadata(wal_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(WalOpenError::Inspect(e)),
            Ok(m) => m,
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(WalOpenError::NotRegular);
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT prevents CreateFile from following symlinks/junctions.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match opts.open(wal_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if is_symlink_open_error(&e) => return Err(WalOpenError::NotRegular),
        Err(e) => return Err(WalOpenError::Open(e)),
        Ok(f) => f,
    };
    match is_regular_disk_file(&file) {
        Err(e) => Err(WalOpenError::Inspect(e)),
        Ok(false) => Err(WalOpenError::NotRegular),
        Ok(true) => Ok(Some(file)),
    }
}

/// Peek `PGAWAL02` ring metadata from `wal_path` read-only without following symlinks.
pub(crate) fn inspect_wal_ring_meta_readonly(
    wal_path: &Path,
) -> Option<pgarbor_storage::wal::WalRingMeta> {
    let file = match open_wal_readonly(wal_path) {
        Ok(Some(f)) => f,
        Ok(None) | Err(_) => return None,
    };
    pgarbor_storage::wal::peek_wal_ring_meta(&ReadOnlyWalFile(file), wal_path)
        .ok()
        .flatten()
}

/// Inspect `<path>.wal` read-only against `container`'s superblock and `page_generation`.
pub(crate) fn inspect_wal_sidecar(path: &Path, container: &Container) -> WalSidecarStatus {
    let wal_path = pgarbor_storage::wal::wal_path_for(path);
    let file = match open_wal_readonly(&wal_path) {
        Ok(None) => return WalSidecarStatus::Absent,
        Ok(Some(f)) => f,
        Err(WalOpenError::NotRegular) => {
            return WalSidecarStatus::Error {
                wal_path,
                message: "micro-WAL path is not a regular file".to_string(),
            };
        }
        Err(WalOpenError::Open(e)) => {
            return WalSidecarStatus::Error {
                wal_path,
                message: format!("could not open micro-WAL: {e}"),
            };
        }
        Err(WalOpenError::Inspect(e)) => {
            return WalSidecarStatus::Error {
                wal_path,
                message: format!("could not inspect micro-WAL: {e}"),
            };
        }
    };
    let page_gen = match read_container_page_generation(container) {
        Ok(g) => g,
        Err(e) => {
            return WalSidecarStatus::Error {
                wal_path,
                message: format!("could not read page generation: {}", e.message),
            };
        }
    };
    let sb = container.superblock();
    let wal_file = ReadOnlyWalFile(file);
    match pgarbor_storage::wal::read_valid_frames(&wal_file, &wal_path, &sb, page_gen) {
        Err(e) => WalSidecarStatus::Error { wal_path, message: e.message.clone() },
        Ok(report) if !report.frames.is_empty() => WalSidecarStatus::PendingFrames {
            wal_path,
            frames: report.frames.len(),
            valid_bytes: report.valid_bytes,
            file_bytes: report.file_bytes,
            ring_meta: report.ring_meta,
        },
        Ok(report) if report.truncated_tail => WalSidecarStatus::TruncatedTail {
            wal_path,
            reason: report.stop_reason.unwrap_or_else(|| "truncated or corrupt tail".to_string()),
            ring_meta: report.ring_meta,
        },
        Ok(report) => WalSidecarStatus::Clean { wal_path, ring_meta: report.ring_meta },
    }
}

/// Fail closed with an actionable message if `<path>.wal` has un-checkpointed frames or errors.
pub(crate) fn ensure_no_pending_wal(path: &Path, container: &Container, action: &str) -> CliResult<()> {
    match inspect_wal_sidecar(path, container) {
        WalSidecarStatus::Absent | WalSidecarStatus::Clean { .. } => Ok(()),
        WalSidecarStatus::PendingFrames { wal_path, frames, .. } => Err(CliError::refused(format!(
            "cannot {action} \"{}\": micro-WAL \"{}\" contains {frames} un-checkpointed frame(s)",
            path.display(),
            wal_path.display()
        ))
        .with_hint("open the database writable to replay and checkpoint pending micro-WAL frames before retrying")),
        WalSidecarStatus::TruncatedTail { wal_path, reason, .. } => Err(CliError::refused(format!(
            "cannot {action} \"{}\": micro-WAL \"{}\" has truncated/corrupt tail ({reason})",
            path.display(),
            wal_path.display()
        ))
        .with_hint("open the database writable (or run pgarbor doctor) to inspect and recover the micro-WAL before retrying")),
        WalSidecarStatus::Error { wal_path, message } => Err(CliError::refused(format!(
            "cannot {action} \"{}\": micro-WAL \"{}\" could not be validated: {message}",
            path.display(),
            wal_path.display()
        ))
        .with_hint("run pgarbor doctor to inspect the database and its micro-WAL sidecar")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_has_init_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing.pga");
        let err = require_exists(&path).expect_err("missing path must fail");
        assert_eq!(err.exit, crate::exit::Exit::NOT_FOUND);
        assert_eq!(err.message, format!("database file \"{}\" does not exist", path.display()));
        assert!(err.hint.as_deref().unwrap_or_default().starts_with("create it with: pgarbor init "));
    }

    #[test]
    fn nearby_database_is_the_closest_pga_file_of_the_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("mydb.pga"), b"").expect("write");
        std::fs::write(dir.path().join("mydbb.txt"), b"").expect("write");
        assert_eq!(nearby_database(&dir.path().join("mydv.pga")), Some(dir.path().join("mydb.pga")));
        assert_eq!(nearby_database(&dir.path().join("mydb")), Some(dir.path().join("mydb.pga")));
        assert_eq!(nearby_database(&dir.path().join("elsewhere.pga")), None);
    }

    #[test]
    fn require_exists_accepts_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("present.pga");
        std::fs::write(&path, b"").expect("write test file");
        assert!(require_exists(&path).is_ok());
    }

    #[test]
    fn garbage_file_is_reported_as_corrupt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("garbage.pga");
        std::fs::write(&path, b"not a database").expect("write test file");
        let err = open_container_readonly(&path, VerifyLevel::Roots).expect_err("garbage must fail");
        assert_eq!(err.exit, crate::exit::Exit::CORRUPT);
        assert!(err.message.contains("not a PGArbor database") || err.message.contains("corrupt"));
    }

    #[derive(Clone, Default)]
    struct TestBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl TestBuf {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().expect("lock")).into_owned()
        }
    }

    impl std::io::Write for TestBuf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn run_cli(args: &[&str]) -> (crate::exit::Exit, String, String) {
        let out = TestBuf::default();
        let err = TestBuf::default();
        let out_c = out.clone();
        let err_c = err.clone();
        let exit = crate::run_with(args.iter().copied(), |cli| {
            crate::ctx::Ctx::with_sinks(cli.json, Box::new(out_c), Box::new(err_c))
        });
        (exit, out.text(), err.text())
    }

    fn write_secret_file(path: &Path, contents: impl AsRef<[u8]>) {
        std::fs::write(path, contents).expect("write key file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod 600");
        }
    }

    #[test]
    fn key_loading_rejects_both_flags_and_parses_formats() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw_path = dir.path().join("raw.key");
        let hex_path = dir.path().join("hex.key");
        let pp_path = dir.path().join("pp.key");
        let pp32_path = dir.path().join("pp32.key");
        write_secret_file(&raw_path, [0x42u8; 32]);
        write_secret_file(&hex_path, format!("hex:{}\n", "42".repeat(32)));
        write_secret_file(&pp_path, "passphrase:correct horse battery staple\n");
        let pp32_text = "passphrase:twentyonecharsecret!!";
        assert_eq!(pp32_text.len(), ENCRYPTION_KEY_LEN);
        write_secret_file(&pp32_path, pp32_text);

        let k_raw = load_encryption_key(None, Some(&raw_path)).expect("load raw").expect("some");
        let k_hex = load_encryption_key(None, Some(&hex_path)).expect("load hex").expect("some");
        assert_eq!(k_raw.as_bytes(), k_hex.as_bytes());

        let k_pp = load_encryption_key(None, Some(&pp_path)).expect("load pp").expect("some");
        assert_ne!(k_pp.as_bytes(), k_raw.as_bytes());

        let k_pp32 = load_encryption_key(None, Some(&pp32_path)).expect("load pp32").expect("some");
        assert_ne!(k_pp32.as_bytes(), pp32_text.as_bytes(), "32-byte passphrase must run KDF, not raw bytes");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let open_path = dir.path().join("open.key");
            std::fs::write(&open_path, [0x42u8; 32]).expect("write open key");
            std::fs::set_permissions(&open_path, std::fs::Permissions::from_mode(0o644)).expect("chmod 644");
            let err = load_encryption_key(None, Some(&open_path)).expect_err("world-readable key must fail");
            assert_eq!(err.exit, crate::exit::Exit::USAGE);
        }

        let err = load_encryption_key(Some("IGNORED_VAR"), Some(&raw_path)).expect_err("both flags");
        assert_eq!(err.exit, crate::exit::Exit::USAGE);
    }

    #[test]
    fn cli_encrypt_exec_compact_doctor_and_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("secret.pga");
        let key_file = dir.path().join("master.key");
        let wrong_key_file = dir.path().join("wrong.key");
        write_secret_file(&key_file, format!("{}\n", "ab".repeat(32)));
        write_secret_file(&wrong_key_file, format!("{}\n", "cd".repeat(32)));

        let db_s = db.to_str().expect("utf8");
        let key_s = key_file.to_str().expect("utf8");
        let wrong_s = wrong_key_file.to_str().expect("utf8");
        let secret = "PGARBOR_CLI_SECRET_MARKER_XYZ123";

        // init --encrypt without key fails with usage exit code 64.
        let (e, _, err) = run_cli(&["pgarbor", "init", "--encrypt", db_s]);
        assert_eq!(e, crate::exit::Exit::USAGE, "{err}");

        // init --encrypt with --key-file succeeds.
        let (e, _, err) = run_cli(&["pgarbor", "init", "--encrypt", "--key-file", key_s, db_s]);
        assert_eq!(e, crate::exit::Exit::OK, "{err}");

        // exec insert & select.
        let sql = format!("CREATE TABLE notes(id int primary key, body text); INSERT INTO notes VALUES (1, '{secret}');");
        let (e, _, err) = run_cli(&["pgarbor", "exec", "--key-file", key_s, db_s, "-c", &sql]);
        assert_eq!(e, crate::exit::Exit::OK, "{err}");

        let (e, out, err) = run_cli(&["pgarbor", "exec", "--key-file", key_s, db_s, "-c", "SELECT body FROM notes"]);
        assert_eq!(e, crate::exit::Exit::OK, "{err}");
        assert!(out.contains(secret), "{out}");

        // Raw file leaks zero plaintext.
        let raw = std::fs::read(&db).expect("read raw");
        assert!(
            !raw.windows(secret.len()).any(|w| w == secret.as_bytes()),
            "raw encrypted .pga leaked plaintext"
        );

        // exec without key fails closed and leaves bytes untouched.
        let (e, _, err) = run_cli(&["pgarbor", "exec", db_s, "-c", "SELECT 1"]);
        assert_eq!(e, crate::exit::Exit::CORRUPT, "{err}");
        assert!(err.contains("encrypted"), "{err}");
        assert_eq!(std::fs::read(&db).expect("raw after no-key"), raw);

        // exec with wrong key fails closed.
        let (e, _, err) = run_cli(&["pgarbor", "exec", "--key-file", wrong_s, db_s, "-c", "SELECT body FROM notes"]);
        assert_ne!(e, crate::exit::Exit::OK, "wrong key must fail: {err}");

        // compact --key-file succeeds and preserves encryption.
        let (e, _, err) = run_cli(&["pgarbor", "compact", "--key-file", key_s, db_s]);
        assert_eq!(e, crate::exit::Exit::OK, "{err}");
        let compacted = std::fs::read(&db).expect("read compacted");
        assert!(
            !compacted.windows(secret.len()).any(|w| w == secret.as_bytes()),
            "compacted .pga leaked plaintext"
        );

        // doctor --key-file succeeds.
        let (e, out, err) = run_cli(&["pgarbor", "doctor", "--key-file", key_s, db_s]);
        assert_eq!(e, crate::exit::Exit::OK, "stdout={out} stderr={err}");

        // Verify data still readable after compact.
        let (e, out, err) = run_cli(&["pgarbor", "exec", "--key-file", key_s, db_s, "-c", "SELECT body FROM notes"]);
        assert_eq!(e, crate::exit::Exit::OK, "{err}");
        assert!(out.contains(secret), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn inspect_wal_sidecar_rejects_symlink_and_non_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("wal_check.pga");
        let db_s = db.to_str().expect("utf8");
        let (e, _, err) = run_cli(&["pgarbor", "init", db_s]);
        assert_eq!(e, crate::exit::Exit::OK, "{err}");

        let container = open_container_readonly(&db, VerifyLevel::Roots).expect("open container");
        assert!(matches!(inspect_wal_sidecar(&db, &container), WalSidecarStatus::Absent));

        let wal_path = pgarbor_storage::wal::wal_path_for(&db);
        let target = dir.path().join("real.wal");
        std::fs::write(&target, b"").expect("write target");
        std::os::unix::fs::symlink(&target, &wal_path).expect("symlink");
        match inspect_wal_sidecar(&db, &container) {
            WalSidecarStatus::Error { message, .. } => {
                assert_eq!(message, "micro-WAL path is not a regular file");
            }
            _ => panic!("expected symlink rejection error"),
        }

        std::fs::remove_file(&wal_path).expect("remove symlink");
        std::fs::create_dir(&wal_path).expect("mkdir wal");
        match inspect_wal_sidecar(&db, &container) {
            WalSidecarStatus::Error { message, .. } => {
                assert_eq!(message, "micro-WAL path is not a regular file");
            }
            _ => panic!("expected directory rejection error"),
        }
    }
}
