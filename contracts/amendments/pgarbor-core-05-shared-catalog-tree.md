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

Not covered: DDL still locks only its database's `cat:version` before re-checking, so two
databases creating the same role name concurrently meet at the `cat:shared_version` write rather
than at the start of the statement. CREATE DATABASE has to handle this.
