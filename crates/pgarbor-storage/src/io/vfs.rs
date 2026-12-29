//! The `Vfs` trait: directory-level operations needed by create/open/compaction/export.
//! CONTRACT. Fully specified here; no lease.
use super::file_io::FileIo;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

// CONTRACT
/// How [`Vfs::open`] opens a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Existing file, read only. NotFound if missing.
    ReadOnly,
    /// Existing file, read-write. NotFound if missing.
    ReadWrite,
    /// Create a new empty file read-write; `ErrorKind::AlreadyExists` if the path exists.
    CreateNew,
    /// Create or truncate to empty, read-write.
    CreateTruncate,
}

impl OpenMode {
    pub fn is_writable(self) -> bool {
        !matches!(self, OpenMode::ReadOnly)
    }
}

// CONTRACT
/// File-system abstraction. Directory operations are NOT durable until `sync_dir(parent)` succeeds
/// (POSIX: a created/renamed/removed name may vanish on power loss without a directory fsync).
///
/// - `open`: see [`OpenMode`]. Returned handle is unlocked.
/// - `exists`: whether a name exists (live view, including non-durable names).
/// - `rename(from, to)`: atomic replace of `to` (POSIX rename(2)). Open handles to the old `to`
///   inode keep reading the old bytes (Unix semantics; MemVfs/FaultVfs emulate this: a handle is
///   bound to its file object, not to its name).
/// - `remove_file`: unlink; open handles stay valid.
/// - `sync_dir(dir)`: make preceding create/rename/remove under `dir` durable. On platforms
///   without directory fsync (Windows) `OsVfs` returns `Ok(())` and documents the gap.
pub trait Vfs: Send + Sync + fmt::Debug {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>>;
    fn exists(&self, path: &Path) -> io::Result<bool>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// Atomically move `from` to an absent `to`; AlreadyExists leaves both unchanged.
    fn rename_noreplace(&self, _from: &Path, _to: &Path) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no-replace publication unsupported"))
    }
    /// Check pathname identity after locking, before reading or changing file bytes.
    fn is_current_file(&self, path: &Path, file: &dyn FileIo) -> io::Result<bool> {
        match self.open(path, OpenMode::ReadOnly) {
            Ok(current) => Ok(current.identity()? == file.identity()?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    /// The host's name for `path`, or `None` if files of this VFS are not files of the host.
    fn host_path(&self, _path: &Path) -> Option<PathBuf> {
        None
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
    /// Whether this VFS transparently encrypts data pages at rest.
    fn is_encrypted(&self) -> bool {
        false
    }
    /// Whether this VFS can carry mutable `<path>.wal` micro-WAL sidecars.
    fn supports_wal_sidecar(&self) -> bool {
        true
    }
}

impl<V: Vfs + ?Sized> Vfs for std::sync::Arc<V> {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        (**self).open(path, mode)
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        (**self).exists(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        (**self).rename(from, to)
    }

    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        (**self).rename_noreplace(from, to)
    }

    fn is_current_file(&self, path: &Path, file: &dyn FileIo) -> io::Result<bool> {
        (**self).is_current_file(path, file)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        (**self).remove_file(path)
    }

    fn host_path(&self, path: &Path) -> Option<PathBuf> {
        (**self).host_path(path)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        (**self).sync_dir(dir)
    }

    fn is_encrypted(&self) -> bool {
        (**self).is_encrypted()
    }

    fn supports_wal_sidecar(&self) -> bool {
        (**self).supports_wal_sidecar()
    }
}

// CONTRACT
/// Parent directory of `path` for `sync_dir`; an empty parent (bare file name) becomes `"."`.
pub fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

// CONTRACT
/// `path` with `suffix` appended to the file name, in the same directory
/// (e.g. `dev.pga` + `.compact-tmp` → `dev.pga.compact-tmp`). Used for temp files that are later
/// renamed over `path`, which must live in the same directory for rename atomicity.
pub fn sibling_path(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths() {
        assert_eq!(parent_dir(Path::new("dev.pga")), PathBuf::from("."));
        assert_eq!(parent_dir(Path::new("/a/dev.pga")), PathBuf::from("/a"));
        assert_eq!(sibling_path(Path::new("/a/dev.pga"), ".tmp"), PathBuf::from("/a/dev.pga.tmp"));
    }
}
