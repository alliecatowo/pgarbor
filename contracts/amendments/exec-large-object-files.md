# exec: server files of lo_import and lo_export

Amends `contracts/crates/pgarbor-exec.md` (`EngineServices`) and `contracts/crates/pgarbor-storage.md` (`Vfs`,
`Container`).

PostgreSQL's server runs in its data directory, so a relative name in `lo_import` or `lo_export` starts there.
A PGArbor database is one file; its data directory for these names is the directory that holds the file, wherever
the process itself runs.

- `Vfs::host_path(path)` is the absolute host name of a file of that VFS, by default `None`: only `OsVfs` has host
  files. `Container::host_path()` and `EngineServices::database_file()` pass it on.
- A database without a host file (in memory) has an empty data directory: importing from it fails with 58P01.
  Exporting into it is 0A000, because there is no place to keep the file, and so is a name that starts with `..`.
- `lo_export` refuses to overwrite the open database file (55006). PostgreSQL has no such file to protect.
