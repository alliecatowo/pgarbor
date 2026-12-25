# 0058 · Portable in-memory databases

Extend API-15 with Rust handle operations `db_open_image(bytes)` and
`db_image(handle)`. Open an existing PGArbor file in a fresh MemVfs, verify
the branch trees and return a database handle. Only in-memory handles can
return a copy of the entire file. No OS path, new encoding, SQL semantics
or C ABI changes. Existing flags and handle lifetime rules stay intact.

The WASM shim accepts a trusted file on a fresh instance before creating its
session on main. The browser swaps instances only after a successful open.
Save requires an idle session. A file contains all branches, snapshots,
roles and potentially old pages. Treat it as sensitive. A copy retains the
database identity and cannot be used as an independent replication peer.
This operation does not carry session state or uncommitted work.
