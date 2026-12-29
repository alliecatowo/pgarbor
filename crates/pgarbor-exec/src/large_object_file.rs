//! Server file path, creation, and OS error helpers for `lo_import` / `lo_export`
//! (and `COPY TO`). Split from `large_object.rs`.

use std::path::{Component, Path, PathBuf};

use pgarbor_catalog::large_object::PAGE_SIZE;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::Datum;

use crate::runtime::Executor;

/// Longest file name PostgreSQL passes to the system (`MAXPGPATH` less the terminator); it cuts longer ones.
const MAX_PATH_LEN: usize = 1023;

/// Bytes `lo_import` and `lo_export` hold of a server file and its object at a time: whole pages.
pub(super) const FILE_CHUNK: u64 = 32 * PAGE_SIZE;

/// The server file name in argument `i`.
pub(super) fn server_file_name(args: &[Datum], i: usize) -> Result<&str> {
    let Some(Datum::Text(name)) = args.get(i) else {
        return Err(PgError::internal("large object file function expects a path"));
    };
    let mut end = name.len().min(MAX_PATH_LEN);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    Ok(&name[..end])
}

/// Where the server file `name` is on the host. As in PostgreSQL a relative name starts in the data
/// directory, which is the directory of the database file (amendment exec-large-object-files). The error
/// is what `action` on the name meets in a database without a file, whose data directory is empty.
pub(super) fn server_path(ex: &Executor, name: &str, action: &str) -> Result<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let missing = || Err(file_error(action, name, &std::io::ErrorKind::NotFound.into()));
    if name.is_empty() {
        return missing();
    }
    if let Some(directory) = ex.cx.se.services.database_file().as_deref().and_then(Path::parent) {
        return Ok(directory.join(path));
    }
    let mut components = path.components().filter(|c| *c != Component::CurDir);
    match (components.next(), components.next()) {
        (None, _) if action == "open" => Err(file_error("read", name, &std::io::ErrorKind::IsADirectory.into())),
        (None, _) => Err(file_error(action, name, &std::io::ErrorKind::IsADirectory.into())),
        (Some(Component::Normal(_)), None) if action == "create" => {
            Err(PgError::unimplemented("EXE-06", "creating a server file in the data directory of an in-memory database"))
        }
        (Some(Component::Normal(_)), _) => missing(),
        _ => Err(PgError::unimplemented("EXE-06", "a server file relative to the data directory of an in-memory database")),
    }
}

/// Creates or truncates the server file `name`, except the open database itself: PostgreSQL keeps no
/// single file whose loss is the loss of the cluster, and truncating this one would be just that.
pub(super) fn create_server_file(ex: &Executor, name: &str) -> Result<std::fs::File> {
    let path = server_path(ex, name, "create")?;
    match create_unless_database(&path, ex.cx.se.services.database_file().as_deref()) {
        Ok(Created::File(file)) => Ok(file),
        Ok(Created::IsDatabase) => Err(PgError::new(
            SqlState::OBJECT_IN_USE,
            format!("could not create server file \"{name}\": it is the open database"),
        )),
        Ok(Created::Unidentified) => Err(unidentified_file()),
        Err(e) => Err(file_error("create", name, &e)),
    }
}

/// What became of a server file that was to be created.
pub(crate) enum Created {
    File(std::fs::File),
    /// The path is the open database, under whatever name.
    IsDatabase,
    /// The path exists, and this system cannot tell whether it is the open database.
    Unidentified,
}

pub(crate) fn unidentified_file() -> PgError {
    PgError::unimplemented("EXE-06", "writing over an existing server file on this system")
}

/// Whether the opened file `target` is the file `database`.
type SameFile = fn(&std::fs::Metadata, &Path) -> bool;

/// [`std::fs::File::create`], unless `path` is the file `database`.
pub(crate) fn create_unless_database(path: &Path, database: Option<&Path>) -> std::io::Result<Created> {
    create_identified(path, database, SAME_FILE)
}

/// The file is opened as it is and emptied only once it is known to be another one. Without `same_file`
/// that cannot be known of a file that exists (a hard link has a path of its own), so only a new file is
/// taken while there is a database to lose.
pub(super) fn create_identified(path: &Path, database: Option<&Path>, same_file: Option<SameFile>) -> std::io::Result<Created> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    if database.is_some() && same_file.is_none() {
        return match options.create_new(true).open(path) {
            Ok(file) => Ok(Created::File(file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Created::Unidentified),
            Err(e) => Err(e),
        };
    }
    let file = options.open(path)?;
    let target = file.metadata()?;
    if let (Some(database), Some(same_file)) = (database, same_file)
        && same_file(&target, database)
    {
        return Ok(Created::IsDatabase);
    }
    // Opening with truncation leaves devices and pipes alone; `set_len` would fail on them.
    if target.is_file() {
        file.set_len(0)?;
    }
    Ok(Created::File(file))
}

#[cfg(unix)]
const SAME_FILE: Option<SameFile> = Some(|target, database| {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(database).is_ok_and(|d| (d.dev(), d.ino()) == (target.dev(), target.ino()))
});

#[cfg(not(unix))]
const SAME_FILE: Option<SameFile> = None;

/// PG `errcode_for_file_access`, with the system's message without Rust's `(os error N)`.
pub(super) fn file_error(action: &str, path: &str, e: &std::io::Error) -> PgError {
    use std::io::ErrorKind as Kind;
    let code = match e.kind() {
        Kind::NotFound => SqlState::UNDEFINED_FILE,
        Kind::PermissionDenied | Kind::ReadOnlyFilesystem => SqlState::INSUFFICIENT_PRIVILEGE,
        Kind::NotADirectory | Kind::IsADirectory => SqlState::WRONG_OBJECT_TYPE,
        Kind::InvalidFilename => SqlState::FILE_NAME_TOO_LONG,
        _ => return PgError::io(&format!("could not {action} server file \"{path}\""), e),
    };
    let text = e.to_string();
    // Without a system error behind it, the text is Rust's own.
    let reason = match e.raw_os_error() {
        Some(_) => text.split(" (os error").next().unwrap_or(&text),
        None if e.kind() == Kind::NotFound => "No such file or directory",
        None if e.kind() == Kind::IsADirectory => "Is a directory",
        None => &text,
    };
    PgError::new(code, format!("could not {action} server file \"{path}\": {reason}"))
}
