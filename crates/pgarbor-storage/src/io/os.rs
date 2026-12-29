//! `OsFile` / `OsVfs`: real files via `std::fs` + `fs2` advisory locks. CONTRACT. Fully implemented.
//!
//! Positional I/O uses `std::os::unix::fs::FileExt` (pread/pwrite) on Unix and
//! `std::os::windows::fs::FileExt` (seek_read/seek_write) on Windows. Other targets (wasm) get
//! `ErrorKind::Unsupported`; use `MemVfs` there.
//!
//! Locking uses `fs2::FileExt` called with fully-qualified syntax, because `std::fs::File` (Rust
//! >= 1.89) has inherent `try_lock_shared`/`unlock` methods with different signatures that would
//! > otherwise win method resolution. fs2 uses `flock(2)` on Unix (lock follows the open file
//! > description; it survives `rename` of the path, which compaction relies on) and `LockFileEx` on
//! > Windows.
use super::file_io::{FileIo, LockMode, WalSyncMethod};
use super::vfs::{OpenMode, Vfs};
use std::fs::{File, OpenOptions as FsOpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

// CONTRACT
/// A real OS file.
#[derive(Debug)]
pub struct OsFile {
    file: File,
    path: PathBuf,
    writable: bool,
    held: Mutex<Option<LockMode>>,
}

impl OsFile {
    /// Wrap an already-open `std::fs::File`.
    pub fn from_std(file: File, path: PathBuf, writable: bool) -> OsFile {
        OsFile { file, path, writable, held: Mutex::new(None) }
    }
    /// Open `path` with `mode` (see [`OpenMode`]).
    pub fn open(path: &Path, mode: OpenMode) -> io::Result<OsFile> {
        let mut o = FsOpenOptions::new();
        match mode {
            OpenMode::ReadOnly => {
                o.read(true);
            }
            OpenMode::ReadWrite => {
                o.read(true).write(true);
            }
            OpenMode::CreateNew => {
                o.read(true).write(true).create_new(true);
            }
            OpenMode::CreateTruncate => {
                o.read(true).write(true).create(true).truncate(true);
            }
        }
        let file = o.open(path)?;
        Ok(OsFile::from_std(file, path.to_path_buf(), mode.is_writable()))
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    fn check_writable(&self) -> io::Result<()> {
        if self.writable {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "file opened read-only"))
        }
    }
}

impl FileIo for OsFile {
    fn identity(&self) -> io::Result<(u64, u64)> {
        #[cfg(unix)] {
            use std::os::unix::fs::MetadataExt;
            let m = self.file.metadata()?;
            Ok((m.dev(), m.ino()))
        }
        #[cfg(not(unix))] {
            Err(io::Error::new(io::ErrorKind::Unsupported, "file identity unsupported on this platform"))
        }
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            // seek_read returns Ok(0) at EOF like pread.
            std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (offset, buf);
            Err(io::Error::new(io::ErrorKind::Unsupported, "positional I/O unsupported on this target"))
        }
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        self.check_writable()?;
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::write_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::FileExt::seek_write(&self.file, buf, offset)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (offset, buf);
            Err(io::Error::new(io::ErrorKind::Unsupported, "positional I/O unsupported on this target"))
        }
    }

    fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    fn sync_barrier(&self) -> io::Result<()> {
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "visionos"
        ))]
        {
            use std::os::unix::io::AsRawFd;
            // Apple `fcntl(F_BARRIERFSYNC)` (man 2 fcntl) calls fsync(2) and issues a hardware
            // write barrier so prior page writes are ordered strictly before the subsequent
            // superblock write, while deferring the volatile-cache flush to the final
            // `sync_data()` (`F_FULLFSYNC`) after the superblock write.
            loop {
                // SAFETY: valid open fd; F_BARRIERFSYNC ignores arg.
                let rc = unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_BARRIERFSYNC, 0) };
                if rc != -1 {
                    return Ok(());
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if matches!(
                    err.raw_os_error(),
                    Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOTTY)
                ) {
                    return self.sync_data();
                }
                return Err(err);
            }
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "visionos"
        )))]
        {
            self.sync_data()
        }
    }

    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn sync_with(&self, method: WalSyncMethod) -> io::Result<()> {
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "visionos"
        ))]
        {
            match method {
                WalSyncMethod::FsyncWritethrough => {
                    use std::os::unix::io::AsRawFd;
                    loop {
                        // SAFETY: valid open fd; F_FULLFSYNC ignores arg.
                        let rc = unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_FULLFSYNC, 0) };
                        if rc != -1 {
                            return Ok(());
                        }
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        if matches!(
                            err.raw_os_error(),
                            Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOTTY)
                        ) {
                            return self.sync_all();
                        }
                        return Err(err);
                    }
                }
                WalSyncMethod::Fsync => self.sync_all(),
                WalSyncMethod::Fdatasync
                | WalSyncMethod::OpenSync
                | WalSyncMethod::OpenDatasync => self.sync_data(),
            }
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "visionos"
        )))]
        {
            match method {
                WalSyncMethod::Fsync => self.sync_all(),
                WalSyncMethod::Fdatasync
                | WalSyncMethod::OpenSync
                | WalSyncMethod::OpenDatasync
                | WalSyncMethod::FsyncWritethrough => self.sync_data(),
            }
        }
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.check_writable()?;
        self.file.set_len(len)
    }

    fn punch_hole(&self, offset: u64, len: u64) -> io::Result<()> {
        self.check_writable()?;
        if len == 0 {
            return Ok(());
        }
        let _end = offset
            .checked_add(len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "punch_hole range overflow"))?;
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::io::AsRawFd;
            let fp_offset = libc::off_t::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "punch_hole offset out of range"))?;
            let fp_length = libc::off_t::try_from(len)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "punch_hole length out of range"))?;
            let mut arg = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset, fp_length };
            loop {
                // SAFETY: valid open fd and initialized fpunchhole_t pointer for the duration of fcntl.
                let rc = unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_PUNCHHOLE, &mut arg) };
                if rc != -1 {
                    return Ok(());
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::unix::io::AsRawFd;
            let off = libc::off_t::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "punch_hole offset out of range"))?;
            let length = libc::off_t::try_from(len)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "punch_hole length out of range"))?;
            loop {
                // SAFETY: valid open fd; FALLOC_FL_KEEP_SIZE preserves logical file size.
                let rc = unsafe {
                    libc::fallocate(
                        self.file.as_raw_fd(),
                        libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                        off,
                        length,
                    )
                };
                if rc != -1 {
                    return Ok(());
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
        {
            let _ = (offset, len);
            Err(io::Error::new(io::ErrorKind::Unsupported, "hole punching unsupported on this platform"))
        }
    }

    fn try_lock(&self, mode: LockMode) -> io::Result<()> {
        let mut held = self.held.lock().map_err(|_| io::Error::other("lock state poisoned"))?;
        if *held == Some(mode) {
            return Ok(());
        }
        let r = match mode {
            LockMode::Shared => fs2::FileExt::try_lock_shared(&self.file),
            LockMode::Exclusive => fs2::FileExt::try_lock_exclusive(&self.file),
        };
        match r {
            Ok(()) => {
                *held = Some(mode);
                Ok(())
            }
            Err(e) => {
                // fs2 reports contention as EWOULDBLOCK (Unix) / ERROR_LOCK_VIOLATION (Windows).
                let contended = e.kind() == io::ErrorKind::WouldBlock
                    || e.raw_os_error() == fs2::lock_contended_error().raw_os_error();
                if contended {
                    Err(io::Error::new(io::ErrorKind::WouldBlock, "file is locked by another process"))
                } else {
                    Err(e)
                }
            }
        }
    }

    fn unlock(&self) -> io::Result<()> {
        let mut held = self.held.lock().map_err(|_| io::Error::other("lock state poisoned"))?;
        if held.is_some() {
            fs2::FileExt::unlock(&self.file)?;
            *held = None;
        }
        Ok(())
    }
}

// CONTRACT
/// The real file system.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsVfs;

impl Vfs for OsVfs {
    fn host_path(&self, path: &Path) -> Option<std::path::PathBuf> {
        std::path::absolute(path).ok()
    }
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        Ok(Box::new(OsFile::open(path, mode)?))
    }
    fn exists(&self, path: &Path) -> io::Result<bool> {
        path.try_exists()
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }
    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))] {
            use std::os::unix::ffi::OsStrExt;
            let src = std::ffi::CString::new(from.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
            let dst = std::ffi::CString::new(to.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
            // SAFETY: both paths are valid NUL-terminated strings for the call duration.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let rc = unsafe { libc::renameat2(libc::AT_FDCWD, src.as_ptr(), libc::AT_FDCWD, dst.as_ptr(), libc::RENAME_NOREPLACE) };
            // RENAME_EXCL must be enforced by the filesystem. Propagate errors
            // rather than retrying with a racy existence check and rename.
            #[cfg(target_os = "macos")]
            // SAFETY: src and dst are live NUL-terminated strings for this call.
            let rc = unsafe { libc::renamex_np(src.as_ptr(), dst.as_ptr(), libc::RENAME_EXCL) };
            if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))] {
            let _ = (from, to);
            Err(io::Error::new(io::ErrorKind::Unsupported, "atomic no-replace rename unsupported on this platform"))
        }
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            File::open(dir)?.sync_all()
        }
        #[cfg(not(unix))]
        {
            // KNOWN GAP: Windows has no portable directory fsync; NTFS journals metadata.
            let _ = dir;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_sync_barrier_succeeds_after_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("barrier.bin");
        let f = OsFile::open(&path, OpenMode::CreateNew).unwrap();
        f.write_all_at(8192, &[0xAB; 8192]).unwrap();
        f.sync_barrier().unwrap();
        f.write_all_at(0, &[0xCD; 4096]).unwrap();
        f.sync_data().unwrap();
        let mut head = [0u8; 4];
        f.read_exact_at(0, &mut head).unwrap();
        assert_eq!(head, [0xCD; 4]);
    }

    #[test]
    fn os_punch_hole_keeps_size_and_zeros_when_supported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("punch.bin");
        let f = OsFile::open(&path, OpenMode::CreateNew).unwrap();
        let buf = vec![0xCDu8; 32768];
        f.write_all_at(0, &buf).unwrap();
        f.sync_all().unwrap();
        match f.punch_hole(8192, 16384) {
            Ok(()) => {
                assert_eq!(f.len().unwrap(), 32768);
                let mut check = vec![0xFFu8; 16384];
                f.read_exact_at(8192, &mut check).unwrap();
                assert!(check.iter().all(|&b| b == 0));
                let mut head = [0u8; 16];
                f.read_exact_at(0, &mut head).unwrap();
                assert!(head.iter().all(|&b| b == 0xCD));
            }
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
            Err(e) => panic!("unexpected punch_hole error: {e}"),
        }
    }
}
