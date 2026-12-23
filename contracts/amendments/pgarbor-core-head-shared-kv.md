# pgarbor-core: BranchHead reads the shared catalog

Status: additive. Touches the `BranchHead` contract in `crates/pgarbor-core/src/engine.rs`.

## Change

- `BranchHead::kv(&self) -> HeadKv<'_>` returns the committed rows of a head as one `KvRead`. Keys of the
  shared catalog (`shared_keys::is_shared_key`: roles, memberships, databases, `cat:shared_version`) are
  read from the shared tree when the head has one; every other key comes from `tree`. It uses the same
  `base_get` / `base_scan` rule as a transaction.
- `pgarbor::bootstrap::read_catalog_of` reads the catalog through `head.kv()` instead of `&head.tree`.

## Why

A committed snapshot read from `head.tree` alone does not see roles created in another database of the
branch. `SET ROLE` after `CREATE ROLE` in database `regression` then failed with `role "x" does not exist`.
PostgreSQL keeps roles cluster-wide.
