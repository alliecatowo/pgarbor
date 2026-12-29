# Parallel DDL v2: plain enum and composite `CREATE TYPE`

Extends [`catalog-parallel-ddl.md`](catalog-parallel-ddl.md) so plain `CREATE TYPE ... AS ENUM` and
`CREATE TYPE ... AS (...)` run as parallel DDL (`ForShare` on `cat:version` plus per-name locks)
instead of upgrading the branch catalog lock to `ForUpdate`.

## Motivation

A transaction that ran parallel DDL (for example `CREATE TABLE price (...)`) held `cat:version`
`FOR SHARE`. Following it with `CREATE TYPE price_input AS (...)` upgraded `cat:version` from
`ForShare` to `ForUpdate`, deadlocking (`40P01`) against another transaction in the same pattern
(seen in `rowtypes` vs `temp` / `alter_table`).

## Parallel statements (added)

- `CREATE TYPE ... AS ENUM (...)` and `CREATE TYPE ... AS (...)` when:
  - the database has no event trigger (`parallel_allowed`);
  - the type uses no user I/O functions (enums and composites use built-in I/O functions; base and
    shell types remain on `ForUpdate`);
  - the type name does not clash with an existing auto-generated array type (`TypeArray` or
    `RowTypeArray`), because `moveArrayTypeName` would modify another existing type or relation;
  - for composite types, every attribute satisfies `free_column` (built-in types, or stored
    enum/domain types and their arrays; not a relation's row type, another composite type, or a
    relation's array type, which a parallel `DROP TABLE` could remove).

## Locking and collision checks

- **Pre-write name locks.** Before entering `run_ddl`, `lock_new_type_names` locks both
  `cat:name:<schema><name>` (covering the type name in `pg_type` and, for composites, the relation
  name in `pg_class`, which share the same key) and `cat:name:<schema>_<name>` (truncated to 63
  bytes via `naming::array_type_name`) in sorted order. If the catalog moved on while waiting, the
  statement returns `catalog_retry`; `name_lost_wait` maps a committed collision on the type name
  to `23505` on `pg_type_typname_nsp_index` and otherwise restarts the statement against the new
  snapshot.
- **Post-write chosen-name check.** `check_new_names` locks all newly created class names and type
  names (including non-canonical chosen `array_type_name` values on created `TypeObj`s and
  `RelKind::CompositeType` relations) in one sorted, deduplicated pass. If the catalog moved on, it
  checks `latest` and reports `23505` on `pg_class` for relation/index/sequence clashes and on
  `pg_type` for type or array-type clashes.

## Still on the one lock / remaining notes

- `CREATE DOMAIN`, base/range/multirange/shell `CREATE TYPE`, `ALTER TYPE`, and `DROP TYPE` remain
  on `ForUpdate`.
- `CREATE TABLE` does not yet pre-lock its canonical array name `_<name>`; if a concurrent
  `CREATE TABLE foo` commits between `lock_new_type_names` and `check_new_names` of
  `CREATE TYPE _foo`, `check_new_names` rejects the clash with `23505` on `pg_type` rather than
  allowing duplicate `(namespace, typname)` rows.
