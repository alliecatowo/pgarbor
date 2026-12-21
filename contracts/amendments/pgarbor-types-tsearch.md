# pgarbor-types: text search values and runtime (fts-core)

Replaces the deferral of `tsvector`/`tsquery` in pgarbor-types-03.

- `Datum` gains `TsVector(Box<tsearch::TsVector>)` and `TsQuery(Box<tsearch::TsQuery>)`.
- Stored row images gain tags `0x1D` (tsvector) and `0x1E` (tsquery); `0x19`-`0x1C` are taken by the network and geometric types on parity/integration: a length-prefixed copy of the
  binary `send` form. Existing tags are unchanged, so there is no format version change.
- `TypeEnv` gains `ts_config(oid)` and `ts_dictionary(oid)`; the defaults answer for builtins.
- `SessionContext` gains `default_ts_config()`; the default returns 0A000.
- `PlanContext` gains `notices`: notices raised while folding constants, reported by the caller.
- New dependency `rust-stemmers = "=1.2.0"` (pure Rust) for the snowball dictionaries. Its English
  stemmer was compared with PostgreSQL's over 234,456 words; the six differences are corrected in
  `tsearch/build.rs`. The other languages have not been compared.
- A new database reports `default_text_search_config = pg_catalog.english` with source
  `configuration file`, as `initdb` leaves it for an English locale.
