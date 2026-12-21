# AIW-260 · Transactional text-search configuration

## Implemented scope

- SQL parses configuration CREATE with PARSER or COPY, ALTER mapping ADD, ALTER,
  REPLACE and DROP, ALTER RENAME, OWNER and SET SCHEMA, and DROP CONFIGURATION.
  COPY snapshots the source parser and dictionary chains. Mapping sequence is
  represented by the order of dictionary OIDs in each token's chain.
- The binder folds identifiers and uses the existing ExtDdl statement route.
  Catalog execution resolves names and validates the operation on the statement
  snapshot. It uses the existing DDL writer, lock, catalog version, and notice
  path. Core transaction and savepoint overlays carry the catalog changes.
- Catalog scans expose configuration, mapping, parser, dictionary and template
  metadata. The default parser, simple configuration and dictionary use
  bootstrap OIDs. Snowball metadata follows the pinned PostgreSQL 18.6
  initialization order in `src/backend/snowball/snowball_create.pl` and
  `snowball.sql.in`. User configurations can refer to the shipped dictionaries.
- CREATE checks target schema rights, parser and source existence, option
  validity and uniqueness. Mapping DDL checks ownership, token types, dictionary
  names and duplicate or missing mappings. DROP MAPPING IF EXISTS notices apply
  to valid token types without a mapping. Unknown token aliases still fail.
- Configuration owner and namespace use the existing ownership and dependency
  graph. The current parser and dictionaries are builtin metadata only.

## Compatibility

A new `ExtObject::TsConfig` variant uses the existing catalog space-1 `x` key
and format-byte 1 JSON envelope. Its payload has `oid`, `name`, `namespace`,
`owner`, `parser`, and `mappings`. Encoded mappings are a JSON object with
decimal token IDs as keys and ordered dictionary OID arrays as values.
`ObjClass::TsConfig` maps to pg_ts_config class OID 3602. The reader continues
to load existing catalog rows. Older binaries cannot decode catalog snapshots
containing the new variant. Existing heap tuple and wire encodings are
unchanged.

Builtin configuration mutation and changes that require user parsers,
dictionaries, or templates still require implementation. Builtin configuration
mutation that reaches a write returns `CAT-EXT-TS` 0A000. The existing
default_text_search_config GUC hook still accepts builtin configurations only.
The `CatalogEnv::lookup_ts_config` API is available for coordinated regconfig
lookup in AIW-70.

## Remaining typed and indexing work

SQL-14 owns miscellaneous expression forms. Text-search literals and `@@`
reach type I/O and normal operator binding, while configuration DDL uses the
extra-statement binder. AIW-220's proposed private typed payloads and diagnostic
sink remain a proposal. TYP-42 needs canonical input and output, separate
PostgreSQL binary codecs, and the empty-query NOTICE forwarded through binding
and execution. TYP-51 needs new tuple tags with exact payload encodings,
validation, and legacy-row compatibility. The types layer still needs strict
matching with SQL NULL, empty queries, weights, prefixes and phrase distances.
Configuration-driven constructors need tokenization and dictionary execution
over the catalog mappings. Ranking, comparison and hashing, key codecs,
operator classes, and text-search indexing remain separate work.

## Files in this amendment

- `contracts/amendments/aiw-text-search.md`
- `crates/pgarbor-sql/src/parser_extra.rs`
- `crates/pgarbor-sql/src/parser_ext.rs`
- `crates/pgarbor-sql/src/ext_stmt.rs`
- `crates/pgarbor-sql/src/binder/ddl_ext.rs`
- `crates/pgarbor-catalog/src/model/common.rs`
- `crates/pgarbor-catalog/src/model/ext.rs`
- `crates/pgarbor-catalog/src/ddl/mod.rs`
- `crates/pgarbor-catalog/src/ddl/text_search.rs`
- `crates/pgarbor-catalog/src/ddl/ext_spec.rs`
- `crates/pgarbor-catalog/src/ddl/ext_run.rs`
- `crates/pgarbor-catalog/src/ddl/ext.rs`
- `crates/pgarbor-catalog/src/ddl/common.rs`
- `crates/pgarbor-catalog/src/ddl/comment.rs`
- `crates/pgarbor-catalog/src/depend.rs`
- `crates/pgarbor-catalog/src/describe.rs`
- `crates/pgarbor-catalog/src/drop.rs`
- `crates/pgarbor-catalog/src/ext.rs`
- `crates/pgarbor-catalog/src/sysfuncs/info.rs`
- `crates/pgarbor-catalog/src/vrel/mod.rs`
- `crates/pgarbor-catalog/src/vrel/text_search.rs`
- `crates/pgarbor-catalog/src/vrel/unsupported_list.inc`
- `crates/pgarbor/tests/sql_text_search_config.rs`
