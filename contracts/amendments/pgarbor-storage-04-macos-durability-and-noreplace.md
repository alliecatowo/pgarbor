# Storage 04: macOS durability, atomic no-replace publication, sync ordering, and Unix socket path portability

Status: ACCEPTED (2026-12-17, deep-audit remediation Lane 1).
Decision: extend `pgarbor-storage-03` with Apple platform durability and no-replace publication, tighten compaction and export `sync_dir` ordering, harden macOS reflink destination checks, and align Unix-domain socket path limits with platform `sockaddr_un.sun_path` sizes. No on-disk field layout changes.

## macOS durability (`OsFile::sync_data`)

- No change. Rust's `File::sync_data` already issues `fcntl(F_FULLFSYNC)` on Apple platforms, so the
  platform-specific override proposed in the original lane was not adopted.

## macOS atomic no-replace publication (`OsVfs::rename_noreplace`)

- (Landed earlier in #28.) `OsVfs::rename_noreplace(from, to)` adds a `#[cfg(target_os = "macos")]` implementation calling `libc::renamex_np(src, dst, libc::RENAME_EXCL)` with NUL-checked `CString` paths (`InvalidInput` on interior NUL).
- macOS reports an existing destination (including a dangling symlink) as `EEXIST` (`ErrorKind::AlreadyExists`), which `ExportBuilder::finish` and `pgarbor-branches` map to SQLSTATE `58P02` without clobbering `to`.
- Linux/Android retain `renameat2(AT_FDCWD, src, AT_FDCWD, dst, RENAME_NOREPLACE)`. Other platforms continue to fail closed with `ErrorKind::Unsupported`.

## Compaction `sync_dir`-before-publish ordering

- In `pgarbor_storage::gc::compact::compact`, directory durability (`vfs.sync_dir(parent_dir(path))` under `SyncMode::Full`) runs after `vfs.rename(temp, path)` and **before** `inner.publish(...)`, while keeping the renamed `file` handle exclusively locked.
- If `sync_dir` fails, the container is poisoned and `compact()` returns `Err` (SQLSTATE `58030`) without advancing the in-memory published `ContainerState` / `commit_seq` visible to concurrent snapshot readers.

## Export lock retention through `sync_dir`

- In `ExportBuilder::finish`, `drop(file)` occurs **after** `if sync { vfs.sync_dir(&dir)... }` so the exclusive lock on the published inode is held through directory durability, matching `ExportBuilder::finish` documentation and `pgarbor_branches::export::verify_and_publish`.

## macOS reflink destination safety (`pgarbor-branches`)

- macOS `clone_file_impl` checks destination presence with `std::fs::symlink_metadata(dst).is_ok()` rather than `dst.exists()`, so dangling symlinks at `dst` fail closed with `58P02` (`destination_exists`).
- On `clonefile` failure (`rc == -1`), `dst` is never unlinked (atomic `clonefile` does not leave a destination file on failure, preventing removal of a pre-existing file or symlink). Best-effort removal of `dst` occurs only if `File::open(dst)` or `sync_all()` fails after `clonefile` succeeded (`rc == 0`).

## Platform Unix-domain socket path limit (`pgarbor-wire`)

- `pgarbor_wire::listener` enforces a platform-accurate `UNIX_PATH_MAX` matching `sizeof(sockaddr_un.sun_path) - 1`:
  - `103` bytes on macOS, iOS, FreeBSD, OpenBSD, NetBSD, and DragonFly (`sun_path[104]`).
  - `107` bytes on Linux and other Unix targets (`sun_path[108]`).
- Paths exceeding `UNIX_PATH_MAX` bytes fail before `bind` with SQLSTATE `58030`:
  `Unix-domain socket path "<path>" is too long (maximum <UNIX_PATH_MAX> bytes)`.

## Evidence

- Regression targets:
  - `crates/pgarbor-storage/tests/macos_durability_noreplace.rs`
  - `crates/pgarbor-storage/tests/export_publication.rs`
  - `crates/pgarbor-branches/src/reflink.rs` (`mod tests` enabled on Linux and macOS)
  - `crates/pgarbor-wire/src/listener.rs` (`mod tests`)
- No `tests/expected/**` or `tests/cases/**` files are changed.
