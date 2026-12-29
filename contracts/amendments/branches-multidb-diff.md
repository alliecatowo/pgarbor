# Amendment: branches-multidb-diff

Status: implemented (Wave 47 Lane B). Amends `pgarbor-branches.md`,
`pgarbor-branch-diff.md`, and `branches-dx-ports-auth.md`.

## Summary

Extends branch diff root resolution (`DiffRoots`) and storage-level three-way
merge comparison (`three_way_diff`) to handle branches with additional logical
databases (`extra_databases`) without breaking existing single-database callers
or wire/JSON contracts.

## Changes

1. **`DiffRoots` (`crates/pgarbor-branches/src/history.rs`, `manager.rs`)**
   - `DiffRoots` carries two non-breaking fields:
     - `pub head_extra_databases: Vec<DatabaseRoot>`
     - `pub base_extra_databases: Vec<DatabaseRoot>`
   - `history::diff_roots` populates `head_extra_databases` from
     `rec.extra_databases.clone()` and `base_extra_databases` from:
     - `DiffBase::ForkPoint`: retained fork point `databases`.
     - `DiffBase::Branch(other)`: `other.extra_databases.clone()`.
     - `DiffBase::Snapshot(label)`: empty when `rec.extra_databases` is empty;
       otherwise returns `0A000` (`BR-06`) because `NamedSnapshot` currently
       stores only a single `root`.
   - The `BR-06` refusal is lifted for `DiffBase::ForkPoint` and
     `DiffBase::Branch`.
   - `BranchManager::diff_roots_all` populates `head_extra_databases` and
     `base_extra_databases` consistently on each returned `DiffRoots`.

2. **Multi-database `three_way_diff` (`crates/pgarbor-branches/src/merge.rs`)**
   - Removes the `reject_extra_databases` call (`BR-MERGE`, `0A000`) from
     `three_way_diff`. `pub fn reject_extra_databases` remains exported for
     callers whose apply path still restricts extra databases (for example
     `pgarbor-cli`).
   - Early-return equality check compares both `data_root` and
     `extra_databases` (`same_extra_roots`), alongside `base.already_up_to_date`.
   - Iterates over the union of `POSTGRES_DATABASE_OID` (5) and all database
     OIDs present in `base.extra_databases`, `r_src.extra_databases`, and
     `r_dst.extra_databases`. Any side missing a database OID is treated as an
     empty tree (`PageId::NONE`).
   - Fast-forward, `theirs_only`, `ours_only`, `convergent`, conflict
     classification, and `max_conflicts` truncation apply uniformly across all
     databases.
   - Public fields on `SpaceThreeWay`, `ThreeWayConflict`, and `ThreeWayReport`
     are untouched:
     - `postgres` (OID 5) conflict `key_hex` values remain unchanged raw hex.
     - Non-`postgres` conflict `key_hex` values are prefixed with
       `db:<oid>:` so identical keys in distinct databases cannot collide.
     - `per_space` is keyed internally by `(Oid, SpaceKind)` so distinct
       databases sharing the same table OID or keyspace do not silently merge
       counts in `report.spaces`.
