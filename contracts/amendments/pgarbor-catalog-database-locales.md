# pgarbor-types / catalog / sql / pgarbor: databases with a locale of their own

Extends `pgarbor-core-create-database` and `pgarbor-types-icu-collations`.

- `TypeEnv::database_text()` is the encoding and default collation of the session's database (`DatabaseText`);
  `TypeEnv::collation_ctype(oid)` says how a user collation classifies characters. `text::locale::Ctype` has
  the three behaviors: ASCII only (`C`), Unicode with simple case mappings (`C.UTF-8`), Unicode with full
  ones (`PG_UNICODE_FAST`, ICU). `FuncCtx::ctype()` is that of the input collation. `RegexFlags::ctype` is new.
- The IR stores collation 100 (`default`) where the default collation is in the order of an ICU locale, and 0
  where it is in code point order. Routines that look at case or character classes also get a collation in code
  point order when it classifies differently than the default one.
- `CatalogEnv::is_icu_collation`, `CatalogEnv::database_encoding`, `CatalogEnv::with_icu_validation_level`.
- `Database` keeps `icu_rules` and `coll_version`. `NewDatabase` and `BoundCreateDatabase` carry every option of
  PostgreSQL's CREATE DATABASE; `ExtraStatement::CreateDatabase` has `DatabaseOption`s with positions.
- `Dictionary::lexize` and `Analyzer` take the `Ctype` of the default collation.

Limits (0A000):

- `en_US.UTF-8` as the default collation under the `libc` provider (BS-6): glibc's order is not implemented.
- Range, list and hash partition keys under an ICU default collation (SQL-14).
