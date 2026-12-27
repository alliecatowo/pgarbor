# 0059 · Named snapshots in the browser

Extend the Rust API-15 handle surface with `branch_directory_json(db)`,
`snapshot_create(db, branch, label)` and `branch_from_snapshot(db, name, branch, label)`.
The directory reads one committed view of live branches. Each entry gives the
branch name, live parent name (empty when unavailable) and its named snapshots
with labels and decimal commit sequence strings. Never expose storage roots.

These use the existing embedded branch operations and error contract. The WASM
shim requires an idle session for changes. Recovery creates a new branch and
leaves the source and its snapshot intact. Only the postgres database is
pinned. Other logical databases come from the source at fork time. A snapshot
does not preserve connection settings, temporary data or editor state. Saving
and reopening the complete file preserves the directory. No new file format,
wire operation or C ABI.
