# Amendment: `pgarbor-pgdata` leaf crate for static PostgreSQL 18.7 tables

Status: ACCEPTED (wave-16-refactor).

## Summary

Adds a new leaf crate `crates/pgarbor-pgdata` holding compiled-in, immutable PostgreSQL 18.7
reference tables extracted from `pgarbor-types` and `pgarbor-catalog`.

## Dependency DAG update (ARCHITECTURE §1)

```
pgarbor-common   (ids, PgError/SqlState, Kv traits, keycodec helpers)      deps: —
pgarbor-pgdata   (pure static PG 18.7 reference tables & plain-data        deps: common
                  descriptor structs; zero runtime logic, no I/O, no locks)
pgarbor-types    (..., re-exports pgarbor_pgdata::catalog_data)            deps: common, pgdata
pgarbor-catalog  (..., re-exports pgarbor_pgdata::builtin)                 deps: common, pgdata, types
```

## Contents

- `catalog_data`: plain-data descriptor structs/enums (`BuiltinType`, `BuiltinProc`,
  `BuiltinOperator`, `BuiltinCast`, `BuiltinAggregate`, `ProcKind`, `Volatility`, `ImplModule`,
  `OprKind`, `CastContext`, `CastMethod`, `AggKind`) and static slices (`TYPES`, `BUILTIN_TYPMOD`,
  `PROCS`, `BUILTIN_PROBIN`, `PGARBOR_PROCS`, `TABLE_AT_OID`, `TABLE_AT_SHAPED_OID`, `OPERATORS`,
  `CASTS`, `AGGREGATES`, `SELECTIVITY`, `SORT_OPERATORS`, `LEAKPROOF`, `COSTLY`,
  `PARALLEL_RESTRICTED`, `PARALLEL_UNSAFE`, `ROWS`, `SQL_BODIES`, `SQL_SOURCES`).
- `builtin`: plain-data descriptor structs (`SysCol`, `SystemRel`, `BuiltinNamespace`,
  `BuiltinRole`, `BuiltinDatabase`, `BuiltinCollation`, `BuiltinAm`, `BuiltinLanguage`,
  `BuiltinTablespace`, `BuiltinExtension`, `TextRows`, `SystemIndex`, `SystemSlot`,
  `SystemColumnStats`) and static slices (`SYSTEM_RELS`, `SYSTEM_REL_COUNT`, `SYSTEM_VIEW_DEFS`,
  `relid`, `NAMESPACES`, `ROLES`, `AUTH_MEMBERS`, `DATABASES`, `COLLATIONS`, `ACCESS_METHODS`,
  `LANGUAGES`, `TABLESPACES`, `EXTENSIONS`, `OPCLASSES`, `OPFAMILIES`, `RANGES`,
  `BUILTIN_DESCRIPTIONS`, `OBJECT_DESCRIPTIONS`, `AMOPS`, `AMPROCS`, `CONVERSIONS`,
  `SYSTEM_INDEXES`, `SYSTEM_NOT_NULLS`, `SYSTEM_SIZES`, `SYSTEM_COLUMN_STATS`).
- `isn_tables`: `contrib/isn` hyphenation range tables.
- `unicode_data`: Unicode 16.0 code point range tables matching PG 18.7.
- `encoding_mb_data`: raw `encoding_mb_data.bin` byte slice (`BLOB`).
- `zoneinfo`: raw `tzdata.bin` byte slice (`BLOB`), `TZDATA_VERSION`, and `ZONES` index.

## Ground rules

- Zero runtime logic: no `OnceLock`, `HashMap`, binary searches, I/O, or mutable state.
- Lookup functions remain in `pgarbor-types::catalog_data` and `pgarbor-catalog::builtin`, which
  re-export the moved types and slices via `pub use` so downstream call sites stay unchanged.
- `BuiltinAggregate::num_direct_args` becomes `pgarbor_types::catalog_data::aggregate_num_direct_args`
  so `pgarbor-pgdata` performs no global table lookups.
- No circular dependencies; synchronous and `wasm32-unknown-unknown` compatible.
