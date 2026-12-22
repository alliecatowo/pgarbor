# pgarbor-core amendment 05: the shared-catalog tree

Replaces "one tree per txn". Roles, memberships, databases, comments on shared catalogs and
`cat:shared_version` (`shared_keys::is_shared_key`) are stored in the tree of database 5.

- `TxnSnapshot` and `BranchHead` gain `shared: Option<TreeSnapshot>`, taken from the same storage
  snapshot; None on database 5. One overlay; reads, scans and commit route by key. Commit advances
  both roots in one storage transaction.
- Key locks on shared keys use database 5 in their tag, on every database.
- OIDs come from one counter per branch (as in PostgreSQL), seeded from every database tree.
- `CatalogVersion` also carries the shared version, so a shared change seen from any database
  invalidates cached snapshots and plans.

- `snapshot_matches_head` takes a list of keys. A writer re-checks both catalog versions, so a role
  change made from another database also rebinds it.
- DDL locks `cat:version` of its database, then `cat:shared_version` before its first shared row
  (`ExecTxn::lock_shared_ddl`, taken by `ExecCatalogStore`). Two databases creating the same role
  name queue there, and the second statement starts again and reports 42710. DDL on local objects
  never takes the second lock. A retry does not undo rows, so a statement that writes local rows
  before shared ones (DROP OWNED, REASSIGN OWNED) takes both locks first.
