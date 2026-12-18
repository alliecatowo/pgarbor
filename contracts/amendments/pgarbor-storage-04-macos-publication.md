# Storage 04 — exclusive export publication on macOS

Proposed for [issue #25](https://github.com/alliecatowo/pgarbor/issues/25).

This extends the platform coverage described in [Storage 03](pgarbor-storage-03-safe-publication-and-recovery.md).
The VFS contract and file format stay unchanged.

On macOS, `OsVfs::rename_noreplace` calls `renamex_np` with `RENAME_EXCL`. The kernel
checks the destination and moves the source in one operation. An occupied name,
including a dangling symlink, leaves both entries unchanged. The existing publication
layer maps an existing destination to SQLSTATE 58P02 and cleans up its own temporary file.
An unsupported filesystem returns an error. There is no retry with ordinary rename.

Tests cover two publishers racing for the same name, a late destination, a dangling
symlink, independent writes after SQL export, snapshot preservation and reopening from the CLI.
