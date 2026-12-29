# PGArbor Contracts v2 — Amendments Rollup Index

This index provides a structured, non-destructive rollup of all historical
contract amendment records under [`contracts/amendments/`](../amendments/).
Per [`AGENTS.md`](../../AGENTS.md), historical amendment files are preserved
verbatim and never deleted or silently rewritten.

- **Total amendment records:** **536**
- **Subsystem groups:** **20**

## Summary by Crate / Subsystem

| Subsystem | Amendments |
| --- | ---: |
| [`pgarbor-catalog`](#pgarbor-catalog) | 123 |
| [`pgarbor-sql`](#pgarbor-sql) | 92 |
| [`pgarbor-exec`](#pgarbor-exec) | 79 |
| [`pgarbor-plan`](#pgarbor-plan) | 59 |
| [`pgarbor-core`](#pgarbor-core) | 49 |
| [`pgarbor-types`](#pgarbor-types) | 31 |
| [`pgarbor-cli`](#pgarbor-cli) | 30 |
| [`pgarbor-wire`](#pgarbor-wire) | 18 |
| [`pgarbor-storage`](#pgarbor-storage) | 13 |
| [`cross-cutting`](#cross-cutting) | 9 |
| [`harness`](#harness) | 9 |
| [`pgarbor-branches`](#pgarbor-branches) | 9 |
| [`pgarbor-common`](#pgarbor-common) | 4 |
| [`extensions`](#extensions) | 3 |
| [`pgarbor-wasm`](#pgarbor-wasm) | 3 |
| [`pgarbor-api`](#pgarbor-api) | 1 |
| [`pgarbor-fault`](#pgarbor-fault) | 1 |
| [`pgarbor-ffi`](#pgarbor-ffi) | 1 |
| [`pgarbor-pgdata`](#pgarbor-pgdata) | 1 |
| [`pgarbor-repl`](#pgarbor-repl) | 1 |

## Detailed Index

### pgarbor-catalog

Count: **123**

| Amendment | Title |
| --- | --- |
| [catalog-added-column-options.md](../amendments/catalog-added-column-options.md) | ColumnSpec carries the foreign options of an added column |
| [catalog-array-column-dependency.md](../amendments/catalog-array-column-dependency.md) | catalog: column and type references depend on the declared array type |
| [catalog-binary-persist.md](../amendments/catalog-binary-persist.md) | Compact Binary Space-1 Catalog (`FORMAT_V3` / `PB1`) |
| [catalog-citext-key-fold.md](../amendments/catalog-citext-key-fold.md) | catalog-citext-key-fold: citext index entries of older builds |
| [catalog-constraint-position.md](../amendments/catalog-constraint-position.md) | Amendment: ConstraintSpec carries the constraint's cursor position |
| [catalog-contrib-extensions.md](../amendments/catalog-contrib-extensions.md) | Bundled extensions (CAT-EXT-05) |
| [catalog-drop-reporting.md](../amendments/catalog-drop-reporting.md) | Objects reported to `sql_drop` |
| [catalog-index-checked-with.md](../amendments/catalog-index-checked-with.md) | catalog: `Index::checked_with` |
| [catalog-internal-functions.md](../amendments/catalog-internal-functions.md) | catalog / sql / types: LANGUAGE internal, CREATE LANGUAGE, transforms |
| [catalog-opclass-key-encoding.md](../amendments/catalog-opclass-key-encoding.md) | catalog-opclass-key-encoding: bpchar and text keys of older builds |
| [catalog-opclass-options.md](../amendments/catalog-opclass-options.md) | pgarbor-catalog: operator class parameters |
| [catalog-owner-set-role-and-aggregate-wording.md](../amendments/catalog-owner-set-role-and-aggregate-wording.md) | Owner change checks and aggregate ownership wording |
| [catalog-parallel-ddl-v2.md](../amendments/catalog-parallel-ddl-v2.md) | Parallel DDL v2: plain enum and composite `CREATE TYPE` |
| [catalog-parallel-ddl.md](../amendments/catalog-parallel-ddl.md) | Parallel DDL (catalog, core, common) |
| [catalog-partition-collation-order.md](../amendments/catalog-partition-collation-order.md) | catalog-partition-collation-order: partitioned tables of older builds |
| [catalog-revoke-membership-option.md](../amendments/catalog-revoke-membership-option.md) | catalog: REVOKE ADMIN \| INHERIT \| SET OPTION FOR a role membership |
| [catalog-schema-usage.md](../amendments/catalog-schema-usage.md) | catalog: name lookup honors USAGE on schemas |
| [catalog-vrel-streaming.md](../amendments/catalog-vrel-streaming.md) | catalog: lazy streaming virtual relation iteration |
| [fk-referenced-partitions.md](../amendments/fk-referenced-partitions.md) | Foreign keys depend on the partitions of a referenced partitioned table |
| [pgarbor-catalog-01-space3-subtag.md](../amendments/pgarbor-catalog-01-space3-subtag.md) | Amendment request pgarbor-catalog-01: catalog metadata keys inside KV space 3 |
| [pgarbor-catalog-02-oid-allocation.md](../amendments/pgarbor-catalog-02-oid-allocation.md) | Amendment request pgarbor-catalog-02: OID allocation is injected, not stored in space 3 |
| [pgarbor-catalog-03-builtin-proc-columns.md](../amendments/pgarbor-catalog-03-builtin-proc-columns.md) | Amendment request pgarbor-catalog-03: more `pg_proc` / `pg_type` / `pg_operator` / `pg_aggregate` columns in `pgarbor_types::catalog_data` |
| [pgarbor-catalog-04-sql-expression-rewriter.md](../amendments/pgarbor-catalog-04-sql-expression-rewriter.md) | Amendment request pgarbor-catalog-04: pgarbor-sql must provide the `ExprRewriter` and canonical deparse |
| [pgarbor-catalog-05-space1-layout.md](../amendments/pgarbor-catalog-05-space1-layout.md) | Amendment request pgarbor-catalog-05: catalog space-1 key layout (refines ARCHITECTURE §9) |
| [pgarbor-catalog-06-domain-graph-safety.md](../amendments/pgarbor-catalog-06-domain-graph-safety.md) | pgarbor-catalog-06: validate recursive type metadata before snapshot publication |
| [pgarbor-catalog-07-statistics-fail-closed.md](../amendments/pgarbor-catalog-07-statistics-fail-closed.md) | pgarbor-catalog-07: statistics scans require real measurements |
| [pgarbor-catalog-08-domain-container-validation.md](../amendments/pgarbor-catalog-08-domain-container-validation.md) | catalog-08: domain validation lists exclude array containers |
| [pgarbor-catalog-09-extensibility-and-inheritance.md](../amendments/pgarbor-catalog-09-extensibility-and-inheritance.md) | pgarbor-catalog amendment: extensibility objects, inheritance and partitioning |
| [pgarbor-catalog-access-method-rewrite.md](../amendments/pgarbor-catalog-access-method-rewrite.md) | FollowUp::RewriteAccessMethod for SET ACCESS METHOD |
| [pgarbor-catalog-acl-request-all.md](../amendments/pgarbor-catalog-acl-request-all.md) | pgarbor-catalog: `AclRequest::all` |
| [pgarbor-catalog-aclexplode.md](../amendments/pgarbor-catalog-aclexplode.md) | pgarbor-catalog: aclexplode |
| [pgarbor-catalog-attach-partition.md](../amendments/pgarbor-catalog-attach-partition.md) | Attaching partitions and partition indexes |
| [pgarbor-catalog-attach-validation.md](../amendments/pgarbor-catalog-attach-validation.md) | pgarbor-catalog: who a violated partition constraint names |
| [pgarbor-catalog-base-type-support.md](../amendments/pgarbor-catalog-base-type-support.md) | pgarbor-catalog: analyze and subscript functions of base types |
| [pgarbor-catalog-block-statistics.md](../amendments/pgarbor-catalog-block-statistics.md) | pgarbor-catalog: page statistics of tables and indexes |
| [pgarbor-catalog-branch-admin-functions.md](../amendments/pgarbor-catalog-branch-admin-functions.md) | Branch administration from SQL |
| [pgarbor-catalog-branch-functions.md](../amendments/pgarbor-catalog-branch-functions.md) | Branch listing from SQL |
| [pgarbor-catalog-builtin-named.md](../amendments/pgarbor-catalog-builtin-named.md) | pgarbor-catalog: `ExtObject::BuiltinNamed` |
| [pgarbor-catalog-builtin-object-acl.md](../amendments/pgarbor-catalog-builtin-object-acl.md) | pgarbor-catalog: privileges of built-in languages and tablespaces |
| [pgarbor-catalog-builtin-schema-acl.md](../amendments/pgarbor-catalog-builtin-schema-acl.md) | pgarbor-catalog: privileges of built-in schemas |
| [pgarbor-catalog-builtin-typmod-probin.md](../amendments/pgarbor-catalog-builtin-typmod-probin.md) | pgarbor-catalog amendment: built-in typmod procedures and C probin |
| [pgarbor-catalog-changed-builtin-objects.md](../amendments/pgarbor-catalog-changed-builtin-objects.md) | pgarbor-catalog: changed built-in objects |
| [pgarbor-catalog-conform-composite.md](../amendments/pgarbor-catalog-conform-composite.md) | pgarbor-catalog: `FollowUp::ConformComposite` |
| [pgarbor-catalog-constraint-triggers.md](../amendments/pgarbor-catalog-constraint-triggers.md) | catalog: constraints know the OIDs of their triggers |
| [pgarbor-catalog-cumulative-statistics.md](../amendments/pgarbor-catalog-cumulative-statistics.md) | Cumulative statistics of tables, indexes and functions |
| [pgarbor-catalog-database-locales.md](../amendments/pgarbor-catalog-database-locales.md) | pgarbor-types / catalog / sql / pgarbor / wire: databases with an encoding and a locale of their own |
| [pgarbor-catalog-ddl-values.md](../amendments/pgarbor-catalog-ddl-values.md) | pgarbor-catalog: fields and calls for DDL catalog values |
| [pgarbor-catalog-default-acl-address.md](../amendments/pgarbor-catalog-default-acl-address.md) | pgarbor-catalog: `ObjClass::DefaultAcl` |
| [pgarbor-catalog-definition-printer.md](../amendments/pgarbor-catalog-definition-printer.md) | Stored definitions are printed for the session that asks |
| [pgarbor-catalog-detach-pending.md](../amendments/pgarbor-catalog-detach-pending.md) | pgarbor-catalog: a partition whose detach is pending |
| [pgarbor-catalog-dropped-object-flags.md](../amendments/pgarbor-catalog-dropped-object-flags.md) | pgarbor-catalog: dropped-object flags |
| [pgarbor-catalog-event-triggers.md](../amendments/pgarbor-catalog-event-triggers.md) | pgarbor-catalog / pgarbor-sql: event triggers |
| [pgarbor-catalog-exclusion.md](../amendments/pgarbor-catalog-exclusion.md) | Exclusion constraints and GiST/SP-GiST |
| [pgarbor-catalog-fk-metadata.md](../amendments/pgarbor-catalog-fk-metadata.md) | Amendment: pg_get_catalog_foreign_keys() returns the catalog foreign keys |
| [pgarbor-catalog-fk-referenced-rows.md](../amendments/pgarbor-catalog-fk-referenced-rows.md) | pgarbor-catalog: foreign key rows for referenced partitions |
| [pgarbor-catalog-followup-origin-table.md](../amendments/pgarbor-catalog-followup-origin-table.md) | Amendment: RequireEmptyTable records its origin |
| [pgarbor-catalog-followup-refuse.md](../amendments/pgarbor-catalog-followup-refuse.md) | Amendment: FollowUp::Refuse replaces RequireEmptyTable |
| [pgarbor-catalog-foreign-data.md](../amendments/pgarbor-catalog-foreign-data.md) | Foreign data objects |
| [pgarbor-catalog-function-row-width.md](../amendments/pgarbor-catalog-function-row-width.md) | pgarbor-catalog: `RelShape::function_natts` |
| [pgarbor-catalog-generated-aliases.md](../amendments/pgarbor-catalog-generated-aliases.md) | pgarbor-catalog: `StoredExpr::generated_aliases` |
| [pgarbor-catalog-identity-sequence-logged.md](../amendments/pgarbor-catalog-identity-sequence-logged.md) | SequenceOptions.logged |
| [pgarbor-catalog-index-copy.md](../amendments/pgarbor-catalog-index-copy.md) | catalog / sql / exec: REINDEX CONCURRENTLY builds a copy |
| [pgarbor-catalog-index-only.md](../amendments/pgarbor-catalog-index-only.md) | pgarbor-catalog: `IndexSpec::only` |
| [pgarbor-catalog-index-state.md](../amendments/pgarbor-catalog-index-state.md) | catalog: an index that is not valid has a state |
| [pgarbor-catalog-index-statistics.md](../amendments/pgarbor-catalog-index-statistics.md) | pgarbor-catalog: index column statistics targets |
| [pgarbor-catalog-large-object-acl.md](../amendments/pgarbor-catalog-large-object-acl.md) | Large object privileges |
| [pgarbor-catalog-matview-am.md](../amendments/pgarbor-catalog-matview-am.md) | Table access methods on views and ALTER TABLE |
| [pgarbor-catalog-membership-options.md](../amendments/pgarbor-catalog-membership-options.md) | pgarbor-catalog: MembershipSpec options are optional (w1a-031) |
| [pgarbor-catalog-namechange-schemas.md](../amendments/pgarbor-catalog-namechange-schemas.md) | NameChange::Type and NameChange::Function carry schema names |
| [pgarbor-catalog-not-null-not-valid.md](../amendments/pgarbor-catalog-not-null-not-valid.md) | pgarbor-catalog: NOT NULL ... NOT VALID |
| [pgarbor-catalog-null-default.md](../amendments/pgarbor-catalog-null-default.md) | StoredExpr gains `null_const` |
| [pgarbor-catalog-object-rights.md](../amendments/pgarbor-catalog-object-rights.md) | pgarbor-catalog: rights that DDL functions check |
| [pgarbor-catalog-parameter-acl.md](../amendments/pgarbor-catalog-parameter-acl.md) | Privileges on configuration parameters |
| [pgarbor-catalog-partition-key-classes.md](../amendments/pgarbor-catalog-partition-key-classes.md) | pgarbor-catalog: collations and operator classes of partition keys |
| [pgarbor-catalog-partition-key-collation.md](../amendments/pgarbor-catalog-partition-key-collation.md) | pgarbor-catalog: collation of a partition key column |
| [pgarbor-catalog-partition-removal-referencing.md](../amendments/pgarbor-catalog-partition-removal-referencing.md) | Partition removal checks name the referencing table |
| [pgarbor-catalog-partitioned-constraints.md](../amendments/pgarbor-catalog-partitioned-constraints.md) | pgarbor-catalog amendment: index constraints of partitioned tables |
| [pgarbor-catalog-partitioned-indexes.md](../amendments/pgarbor-catalog-partitioned-indexes.md) | pgarbor-catalog: partitioned indexes |
| [pgarbor-catalog-pinned-function.md](../amendments/pgarbor-catalog-pinned-function.md) | `function_candidates`: a call pinned to one function |
| [pgarbor-catalog-policies-rules.md](../amendments/pgarbor-catalog-policies-rules.md) | pgarbor-catalog amendment: policies and rules in the relation model |
| [pgarbor-catalog-publication-members.md](../amendments/pgarbor-catalog-publication-members.md) | Publication membership and subscriptions |
| [pgarbor-catalog-relallfrozen.md](../amendments/pgarbor-catalog-relallfrozen.md) | pgarbor-catalog: statistics import |
| [pgarbor-catalog-rename-schema-rewriter.md](../amendments/pgarbor-catalog-rename-schema-rewriter.md) | rename_schema takes the expression rewriter |
| [pgarbor-catalog-rename-schema.md](../amendments/pgarbor-catalog-rename-schema.md) | pgarbor-catalog: rename_schema takes an ExprRewriter |
| [pgarbor-catalog-rename-statement-texts.md](../amendments/pgarbor-catalog-rename-statement-texts.md) | pgarbor-catalog: renames rewrite rule and routine body texts |
| [pgarbor-catalog-review-130-followups.md](../amendments/pgarbor-catalog-review-130-followups.md) | pgarbor-catalog: review-130 follow-ups |
| [pgarbor-catalog-role-admin-check.md](../amendments/pgarbor-catalog-role-admin-check.md) | pgarbor-catalog: ADMIN OPTION check for membership changes (pg187-rights-stats) |
| [pgarbor-catalog-role-settings.md](../amendments/pgarbor-catalog-role-settings.md) | pgarbor-catalog: per-database and cluster-wide role settings |
| [pgarbor-catalog-routine-hooks.md](../amendments/pgarbor-catalog-routine-hooks.md) | Routine support functions and language validators |
| [pgarbor-catalog-seclabel.md](../amendments/pgarbor-catalog-seclabel.md) | Amendment pgarbor-catalog-seclabel: security labels |
| [pgarbor-catalog-sequence-stored-value.md](../amendments/pgarbor-catalog-sequence-stored-value.md) | pgarbor-catalog: `SequenceStateRow::stored_value` |
| [pgarbor-catalog-server-statistics.md](../amendments/pgarbor-catalog-server-statistics.md) | Statistics of the server and its databases |
| [pgarbor-catalog-shared-subscriptions.md](../amendments/pgarbor-catalog-shared-subscriptions.md) | pgarbor-catalog: subscriptions are shared rows |
| [pgarbor-catalog-statistics-writes.md](../amendments/pgarbor-catalog-statistics-writes.md) | pgarbor-catalog-statistics-writes |
| [pgarbor-catalog-statistics.md](../amendments/pgarbor-catalog-statistics.md) | pgarbor-catalog-statistics |
| [pgarbor-catalog-sticky-relation-flags.md](../amendments/pgarbor-catalog-sticky-relation-flags.md) | pgarbor-catalog: sticky `relhassubclass` / `relhasindex` |
| [pgarbor-catalog-stored-casts.md](../amendments/pgarbor-catalog-stored-casts.md) | pgarbor-catalog: stored expressions remember their casts |
| [pgarbor-catalog-stored-guc-authorization.md](../amendments/pgarbor-catalog-stored-guc-authorization.md) | Amendment: authorization provenance for role and database settings |
| [pgarbor-catalog-stored-names.md](../amendments/pgarbor-catalog-stored-names.md) | pgarbor-catalog: stored text resolves by recorded dependencies |
| [pgarbor-catalog-stored-shapes.md](../amendments/pgarbor-catalog-stored-shapes.md) | StoredExpr::shapes (pgarbor-catalog), ColumnMark (pgarbor-sql IR) |
| [pgarbor-catalog-stored-xml-names.md](../amendments/pgarbor-catalog-stored-xml-names.md) | pgarbor-catalog: StoredExpr records XML name lists |
| [pgarbor-catalog-system-column-acls.md](../amendments/pgarbor-catalog-system-column-acls.md) | pgarbor-catalog: privileges on system columns |
| [pgarbor-catalog-table-am.md](../amendments/pgarbor-catalog-table-am.md) | pgarbor-catalog: table access method |
| [pgarbor-catalog-table-at.md](../amendments/pgarbor-catalog-table-at.md) | pgarbor_table_at(branch, table) |
| [pgarbor-catalog-tablespaces.md](../amendments/pgarbor-catalog-tablespaces.md) | catalog / core / exec / sql: tablespaces |
| [pgarbor-catalog-temp-relations.md](../amendments/pgarbor-catalog-temp-relations.md) | pgarbor-catalog: temporary relations |
| [pgarbor-catalog-temporal-keys.md](../amendments/pgarbor-catalog-temporal-keys.md) | Keys WITHOUT OVERLAPS and foreign keys with PERIOD |
| [pgarbor-catalog-toast-catalogs.md](../amendments/pgarbor-catalog-toast-catalogs.md) | Amendment: system catalogs have their TOAST tables |
| [pgarbor-catalog-toast-names.md](../amendments/pgarbor-catalog-toast-names.md) | Amendment: names of TOAST relations, and row locks on pg_class |
| [pgarbor-catalog-toast-relations.md](../amendments/pgarbor-catalog-toast-relations.md) | pgarbor-catalog: TOAST relations |
| [pgarbor-catalog-ts-parsers.md](../amendments/pgarbor-catalog-ts-parsers.md) | pgarbor-catalog: user text search parsers and templates |
| [pgarbor-catalog-type-acl.md](../amendments/pgarbor-catalog-type-acl.md) | pgarbor-catalog: privileges of types without a stored row |
| [pgarbor-catalog-type-temp-lookup.md](../amendments/pgarbor-catalog-type-temp-lookup.md) | pgarbor-catalog: unqualified type names search the temp schema |
| [pgarbor-catalog-typed-tables-of.md](../amendments/pgarbor-catalog-typed-tables-of.md) | pgarbor-catalog: `CatalogSnapshot::typed_tables_of` |
| [pgarbor-catalog-user-index-classes.md](../amendments/pgarbor-catalog-user-index-classes.md) | pgarbor-catalog / pgarbor-exec: indexes on user operator classes and access methods |
| [pgarbor-catalog-user-types.md](../amendments/pgarbor-catalog-user-types.md) | pgarbor-catalog: shell, base, range and multirange types |
| [pgarbor-catalog-using-index.md](../amendments/pgarbor-catalog-using-index.md) | pgarbor-catalog: `ConstraintSpecKind::UsingIndex` |
| [pgarbor-catalog-view-updatability.md](../amendments/pgarbor-catalog-view-updatability.md) | pgarbor-catalog: `SessionInfo::view_updatable_events` |
| [pgarbor-catalog-viewdef-search-path.md](../amendments/pgarbor-catalog-viewdef-search-path.md) | pgarbor-catalog: `SessionCatalog::print_viewdef` |
| [pgarbor-fdw-handlers.md](../amendments/pgarbor-fdw-handlers.md) | Foreign-data wrapper handlers (FDW-1) |
| [pgarbor-role-dependent-plans.md](../amendments/pgarbor-role-dependent-plans.md) | pgarbor-sql / pgarbor-plan: statements bound for one role, and row-lock privileges |
| [pgarbor-table-at-relation-identity.md](../amendments/pgarbor-table-at-relation-identity.md) | Cross-branch table identity |
| [pgarbor-table-at-role-identities.md](../amendments/pgarbor-table-at-role-identities.md) | Cross-branch session identity |

### pgarbor-sql

Count: **92**

| Amendment | Title |
| --- | --- |
| [pgarbor-rule-select-results.md](../amendments/pgarbor-rule-select-results.md) | SELECT actions of rules return their rows |
| [pgarbor-sql-01-sqlparser-gaps.md](../amendments/pgarbor-sql-01-sqlparser-gaps.md) | Amendment request pgarbor-sql-01: sqlparser 0.63 gaps and how pgarbor-sql routes around them |
| [pgarbor-sql-02-opclass-lookup.md](../amendments/pgarbor-sql-02-opclass-lookup.md) | Amendment request pgarbor-sql-02: operator class lookup by name |
| [pgarbor-sql-03-maintenance-routine-comment.md](../amendments/pgarbor-sql-03-maintenance-routine-comment.md) | Amendment request pgarbor-sql-03: maintenance option lists, COMMENT on routines, MERGE RETURNING WITH |
| [pgarbor-sql-04-alter-index-view-type.md](../amendments/pgarbor-sql-04-alter-index-view-type.md) | Amendment request pgarbor-sql-04: ALTER INDEX / ALTER VIEW option forms, ALTER INDEX TABLESPACE, ALTER TYPE SET SCHEMA |
| [pgarbor-sql-05-extensibility-statements.md](../amendments/pgarbor-sql-05-extensibility-statements.md) | pgarbor-sql amendment: extensibility statements |
| [pgarbor-sql-06-table-hierarchies.md](../amendments/pgarbor-sql-06-table-hierarchies.md) | pgarbor-sql amendment: table hierarchies |
| [pgarbor-sql-07-plpgsql-parser-and-bind-hook.md](../amendments/pgarbor-sql-07-plpgsql-parser-and-bind-hook.md) | pgarbor-sql amendment: PL/pgSQL parser and procedural bind hook |
| [pgarbor-sql-08-maintenance-transactions.md](../amendments/pgarbor-sql-08-maintenance-transactions.md) | Transaction restrictions for maintenance commands |
| [pgarbor-sql-08-rule-privileges.md](../amendments/pgarbor-sql-08-rule-privileges.md) | Rule privileges (`checkAsUser`) |
| [pgarbor-sql-09-virtual-whole-row.md](../amendments/pgarbor-sql-09-virtual-whole-row.md) | Whole-row reads of relations with virtual generated columns |
| [pgarbor-sql-10-outer-column-names.md](../amendments/pgarbor-sql-10-outer-column-names.md) | Stored queries qualify the columns of enclosing queries |
| [pgarbor-sql-alter-database-actions.md](../amendments/pgarbor-sql-alter-database-actions.md) | Amendment: ALTER DATABASE actions (w1b-045) |
| [pgarbor-sql-alter-default-privileges.md](../amendments/pgarbor-sql-alter-default-privileges.md) | Amendment: ALTER DEFAULT PRIVILEGES is parsed and validated (pgarbor-sql) |
| [pgarbor-sql-alter-table-recursion.md](../amendments/pgarbor-sql-alter-table-recursion.md) | ALTER TABLE recursion |
| [pgarbor-sql-call-columns.md](../amendments/pgarbor-sql-call-columns.md) | pgarbor-sql: `BoundCall::columns` |
| [pgarbor-sql-cluster-verbose.md](../amendments/pgarbor-sql-cluster-verbose.md) | pgarbor-sql: CLUSTER VERBOSE |
| [pgarbor-sql-column-size-provenance.md](../amendments/pgarbor-sql-column-size-provenance.md) | Stored-column provenance for pg_column_size |
| [pgarbor-sql-computed-range.md](../amendments/pgarbor-sql-computed-range.md) | pgarbor-sql: `RangeKind::Computed`, `JoinKind::Semi` and `JoinKind::Anti` |
| [pgarbor-sql-conflict-constraint-identity.md](../amendments/pgarbor-sql-conflict-constraint-identity.md) | Named ON CONFLICT constraint identity |
| [pgarbor-sql-const-equality.md](../amendments/pgarbor-sql-const-equality.md) | pgarbor-sql: equality of constants in `BoundExpr` |
| [pgarbor-sql-copy-convert-selectively.md](../amendments/pgarbor-sql-copy-convert-selectively.md) | Amendment: COPY `convert_selectively` option |
| [pgarbor-sql-cte-aliases.md](../amendments/pgarbor-sql-cte-aliases.md) | BoundCte.aliases |
| [pgarbor-sql-cte-body.md](../amendments/pgarbor-sql-cte-body.md) | pgarbor-sql: CteEntry carries the bound body |
| [pgarbor-sql-cte-collations.md](../amendments/pgarbor-sql-cte-collations.md) | pgarbor-sql: CTE column collations |
| [pgarbor-sql-detach-mode.md](../amendments/pgarbor-sql-detach-mode.md) | pgarbor-sql: `DetachMode` |
| [pgarbor-sql-dml-policies.md](../amendments/pgarbor-sql-dml-policies.md) | UPDATE and DELETE carry their row security conditions apart from WHERE |
| [pgarbor-sql-drop-index-concurrently.md](../amendments/pgarbor-sql-drop-index-concurrently.md) | pgarbor-sql: `BoundDrop::concurrently` |
| [pgarbor-sql-explain-serialize.md](../amendments/pgarbor-sql-explain-serialize.md) | EXPLAIN SERIALIZE |
| [pgarbor-sql-grouping-level.md](../amendments/pgarbor-sql-grouping-level.md) | pgarbor-sql: GROUPING of an outer query level |
| [pgarbor-sql-identity-sequence-name.md](../amendments/pgarbor-sql-identity-sequence-name.md) | Amendment request: identity `SEQUENCE NAME` and order-free identity option lists |
| [pgarbor-sql-input-collation.md](../amendments/pgarbor-sql-input-collation.md) | pgarbor-sql: `FuncCallExpr::input_collation` |
| [pgarbor-sql-insert-target-pos.md](../amendments/pgarbor-sql-insert-target-pos.md) | Amendment: pgarbor-sql INSERT target position and common-type error position |
| [pgarbor-sql-join-alias.md](../amendments/pgarbor-sql-join-alias.md) | pgarbor-sql: the IR keeps a parenthesized join's alias |
| [pgarbor-sql-jsonb-subscript-assign.md](../amendments/pgarbor-sql-jsonb-subscript-assign.md) | pgarbor-sql: `SubscriptAssignExpr` over jsonb |
| [pgarbor-sql-lock-targets.md](../amendments/pgarbor-sql-lock-targets.md) | pgarbor-sql: relations a statement locks |
| [pgarbor-sql-maintenance-lists.md](../amendments/pgarbor-sql-maintenance-lists.md) | Amendment: VACUUM / ANALYZE table lists and column lists in `ExtraStatement::Maintenance` |
| [pgarbor-sql-marked-insert-projection.md](../amendments/pgarbor-sql-marked-insert-projection.md) | INSERT source projection identity and conflict target positions |
| [pgarbor-sql-nested-insert-assignment.md](../amendments/pgarbor-sql-nested-insert-assignment.md) | Nested INSERT assignments |
| [pgarbor-sql-plpgsql-compile.md](../amendments/pgarbor-sql-plpgsql-compile.md) | pgarbor-sql: PL/pgSQL compilation |
| [pgarbor-sql-pretty-viewdef.md](../amendments/pgarbor-sql-pretty-viewdef.md) | Pretty-printed view definitions |
| [pgarbor-sql-record-fields.md](../amendments/pgarbor-sql-record-fields.md) | pgarbor-sql: WITH frame entries carry the fields of record columns |
| [pgarbor-sql-regconstant-validation.md](../amendments/pgarbor-sql-regconstant-validation.md) | Stored regtype constant dependencies |
| [pgarbor-sql-reindex-multiple.md](../amendments/pgarbor-sql-reindex-multiple.md) | pgarbor-sql: `MaintenanceKind::ReindexMultiple` |
| [pgarbor-sql-reindex-not-owner.md](../amendments/pgarbor-sql-reindex-not-owner.md) | pgarbor-sql: `MaintenanceKind::ReindexNotOwner` |
| [pgarbor-sql-reindex-options.md](../amendments/pgarbor-sql-reindex-options.md) | pgarbor-sql: REINDEX option list (w1a-014) |
| [pgarbor-sql-reindex-owner.md](../amendments/pgarbor-sql-reindex-owner.md) | REINDEX by a role without the right to it |
| [pgarbor-sql-returning-old-new.md](../amendments/pgarbor-sql-returning-old-new.md) | RETURNING OLD / NEW (pgarbor-sql, pgarbor-plan) |
| [pgarbor-sql-rewrite-rls-merge.md](../amendments/pgarbor-sql-rewrite-rls-merge.md) | pgarbor-sql amendment: MERGE, auto-updatable views, row-level security, POLICY DDL |
| [pgarbor-sql-rls-column-privileges.md](../amendments/pgarbor-sql-rls-column-privileges.md) | pgarbor-sql: `AccessNeeded::rls_wrapper` |
| [pgarbor-sql-rls-write-checks.md](../amendments/pgarbor-sql-rls-write-checks.md) | pgarbor-sql: row-security checks of existing rows |
| [pgarbor-sql-routine-statements.md](../amendments/pgarbor-sql-routine-statements.md) | pgarbor-sql: routine statements |
| [pgarbor-sql-row-explicit-cast.md](../amendments/pgarbor-sql-row-explicit-cast.md) | pgarbor-sql: RowExpr records an explicit cast |
| [pgarbor-sql-rules.md](../amendments/pgarbor-sql-rules.md) | Rewrite rules (rules-views lane) |
| [pgarbor-sql-search-cycle.md](../amendments/pgarbor-sql-search-cycle.md) | pgarbor-sql: `BoundCte::search_cycle` |
| [pgarbor-sql-seq-role-options.md](../amendments/pgarbor-sql-seq-role-options.md) | Amendment request: order-free CREATE SEQUENCE and CREATE/ALTER ROLE option lists |
| [pgarbor-sql-sqljson-constructors.md](../amendments/pgarbor-sql-sqljson-constructors.md) | pgarbor-sql: SQL/JSON constructors keep their identity in the IR |
| [pgarbor-sql-sqljson-ir.md](../amendments/pgarbor-sql-sqljson-ir.md) | pgarbor-sql: SQL/JSON expression nodes |
| [pgarbor-sql-stored-settings.md](../amendments/pgarbor-sql-stored-settings.md) | pgarbor-sql: settings stored for a role or a database |
| [pgarbor-sql-stored-text-scope.md](../amendments/pgarbor-sql-stored-text-scope.md) | pgarbor-sql: scope of stored text |
| [pgarbor-sql-subassign-insert.md](../amendments/pgarbor-sql-subassign-insert.md) | pgarbor-sql: element and field assignment in INSERT, array elements in UPDATE |
| [pgarbor-sql-subscript-assign.md](../amendments/pgarbor-sql-subscript-assign.md) | pgarbor-sql: element assignment in UPDATE SET |
| [pgarbor-sql-transition-tables.md](../amendments/pgarbor-sql-transition-tables.md) | pgarbor-sql-transition-tables: transition tables of AFTER triggers |
| [pgarbor-sql-truncate-named.md](../amendments/pgarbor-sql-truncate-named.md) | Amendment: TRUNCATE names the tables it checks (SQL-38, EXE-37) |
| [pgarbor-sql-utility-variables.md](../amendments/pgarbor-sql-utility-variables.md) | pgarbor-sql: utility statements and routine variables |
| [pgarbor-sql-view-write-privileges.md](../amendments/pgarbor-sql-view-write-privileges.md) | pgarbor-sql: privileges of writes, and what an error may show |
| [pgarbor-sql-void-inline.md](../amendments/pgarbor-sql-void-inline.md) | Amendment: VOID-returning SQL functions are inlined |
| [pgarbor-sql-with-item-requirements.md](../amendments/pgarbor-sql-with-item-requirements.md) | pgarbor-sql: what a WITH item carries |
| [pgarbor-sql-written-grouping.md](../amendments/pgarbor-sql-written-grouping.md) | pgarbor-sql: `GroupBy` keeps the clause as it was written |
| [pgarbor-sql-xml.md](../amendments/pgarbor-sql-xml.md) | Amendment: SQL/XML |
| [range-entry-written-alias.md](../amendments/range-entry-written-alias.md) | RangeEntry records a written alias |
| [sql-access-method-drop-list.md](../amendments/sql-access-method-drop-list.md) | Amendment: DROP ACCESS METHOD lists |
| [sql-alter-matview-cmds.md](../amendments/sql-alter-matview-cmds.md) | Amendment: ALTER MATERIALIZED VIEW subcommand list (sql, unit w1b-012) |
| [sql-call-outputs.md](../amendments/sql-call-outputs.md) | CALL outputs in the bound IR |
| [sql-coerce-to-domain-container.md](../amendments/sql-coerce-to-domain-container.md) | sql — CoerceToDomain for container literals (INTEGRITY-VALUES) |
| [sql-cte-future-names.md](../amendments/sql-cte-future-names.md) | sql: CteFrame records WITH item names (forward-reference hint) |
| [sql-drop-role-and-copy-rule-privileges.md](../amendments/sql-drop-role-and-copy-rule-privileges.md) | Amendment: preserve role specifiers and COPY rule privileges through execution |
| [sql-explain-options.md](../amendments/sql-explain-options.md) | pgarbor-sql: ExplainOptions |
| [sql-inference-quals.md](../amendments/sql-inference-quals.md) | sql: `COLLATE` and operator class on ON CONFLICT inference elements |
| [sql-insert-target-pos.md](../amendments/sql-insert-target-pos.md) | sql: InsertTargetCol carries the column-list position |
| [sql-insert-written-targets.md](../amendments/sql-insert-written-targets.md) | sql: BoundInsert keeps indirected column targets as written |
| [sql-join-alias-row-nulling.md](../amendments/sql-join-alias-row-nulling.md) | pgarbor-sql: `NsItem.join_row` |
| [sql-json-array-query-sublink.md](../amendments/sql-json-array-query-sublink.md) | Amendment: JSON_ARRAY subquery over structured values |
| [sql-outer-aggregates.md](../amendments/sql-outer-aggregates.md) | Aggregates evaluated by an enclosing query |
| [sql-tablesample.md](../amendments/sql-tablesample.md) | TABLESAMPLE in the bound IR |
| [sql-where-current-of.md](../amendments/sql-where-current-of.md) | WHERE CURRENT OF |
| [sql-whole-row-expressions.md](../amendments/sql-whole-row-expressions.md) | sql / plan / exec / catalog: whole-row references in stored expressions |
| [sql-written-query-shapes.md](../amendments/sql-written-query-shapes.md) | sql / catalog: keep how a query was written |
| [sqltext-2-explain-option-errors.md](../amendments/sqltext-2-explain-option-errors.md) | sqltext-2: EXPLAIN option errors are raised when the statement runs |
| [stackfix-composite-field-collation.md](../amendments/stackfix-composite-field-collation.md) | Amendment: composite fields carry their declared collation |
| [stackfix-index-expression-collation.md](../amendments/stackfix-index-expression-collation.md) | Amendment: expression index keys record their derived collation |
| [w2b-004-normalize-sql-syntax.md](../amendments/w2b-004-normalize-sql-syntax.md) | Amendment: `NORMALIZE(src, form)` deparse flag |

### pgarbor-exec

Count: **79**

| Amendment | Title |
| --- | --- |
| [0031-sql-cursors.md](../amendments/0031-sql-cursors.md) | 0031 — Simple Query SQL cursors (AIW-3) |
| [exec-announcement-writer-lock.md](../amendments/exec-announcement-writer-lock.md) | pgarbor-exec: naming the subtransaction that announced a row |
| [exec-concurrent-index.md](../amendments/exec-concurrent-index.md) | exec: CREATE INDEX and REINDEX CONCURRENTLY let others write |
| [exec-cursor-execution.md](../amendments/exec-cursor-execution.md) | Cursors run their query as their rows are fetched |
| [exec-ddl-latest-rows.md](../amendments/exec-ddl-latest-rows.md) | DDL reads the latest rows under a transaction snapshot |
| [exec-epq-join.md](../amendments/exec-epq-join.md) | pgarbor-exec: `EpqPolicy::join` |
| [exec-epq-rerun.md](../amendments/exec-epq-rerun.md) | pgarbor-exec: EpqPolicy runs a join again |
| [exec-event-trigger-commands.md](../amendments/exec-event-trigger-commands.md) | pgarbor-exec / pgarbor-catalog / pgarbor-sql: `pg_event_trigger_ddl_commands()` |
| [exec-gin-pending-list.md](../amendments/exec-gin-pending-list.md) | GIN pending list (exec) |
| [exec-gist-spgist-trees-and-bulk-index.md](../amendments/exec-gist-spgist-trees-and-bulk-index.md) | exec: sorted bulk B+tree index builder and GiST / SP-GiST tree traversal |
| [exec-heap-space.md](../amendments/exec-heap-space.md) | exec / storage keys: space of dead rows |
| [exec-index-stored-columns.md](../amendments/exec-index-stored-columns.md) | exec / types: columns stored in index entries |
| [exec-isolation-behavior.md](../amendments/exec-isolation-behavior.md) | Amendment: notices ahead of lock waits, and the queries behind them |
| [exec-join-key-types.md](../amendments/exec-join-key-types.md) | Join keys of two types of one family |
| [exec-large-object-files.md](../amendments/exec-large-object-files.md) | exec: server files of lo_import and lo_export |
| [exec-locking-cursors.md](../amendments/exec-locking-cursors.md) | Core, exec, session: cursors that lock rows |
| [exec-relation-size.md](../amendments/exec-relation-size.md) | exec / catalog: relation sizes and configuration reload |
| [exec-row-order.md](../amendments/exec-row-order.md) | Common, core, exec, branches: physical order of rows |
| [exec-row-sub-link-test.md](../amendments/exec-row-sub-link-test.md) | Row sub-links with a test (`SubLink` / `SubPlanRef` of kind `Row`) |
| [exec-table-locks-before-catalog-lock.md](../amendments/exec-table-locks-before-catalog-lock.md) | Table locks come before the catalog lock |
| [exec-toast-pinned-values.md](../amendments/exec-toast-pinned-values.md) | exec / storage format: an unchanged value that stays out of line |
| [exec-toast-values.md](../amendments/exec-toast-values.md) | exec / storage format: values stored out of line |
| [exec-txid-assignment.md](../amendments/exec-txid-assignment.md) | exec: transaction id assignment and next-id peek |
| [exec-txid-late-assignment.md](../amendments/exec-txid-late-assignment.md) | The SQL-visible transaction id is allocated when first assigned |
| [exec-txid-status-aborted.md](../amendments/exec-txid-status-aborted.md) | Amendment — `txid_status` reports rolled-back transactions |
| [p35-record-result-shape.md](../amendments/p35-record-result-shape.md) | Anonymous record columns keep their field types for output |
| [pgarbor-exec-01-unique-null-entries.md](../amendments/pgarbor-exec-01-unique-null-entries.md) | Amendment request pgarbor-exec-01: index entry layout for NULLs in unique indexes (extends ARCHITECTURE §4) |
| [pgarbor-exec-02-upstream-requirements.md](../amendments/pgarbor-exec-02-upstream-requirements.md) | Amendment request pgarbor-exec-02: requirements of the executor on pgarbor-plan, pgarbor-sql and the embedding session |
| [pgarbor-exec-03-fail-closed-security.md](../amendments/pgarbor-exec-03-fail-closed-security.md) | Refuse unenforced row security and deferred constraints |
| [pgarbor-exec-08-guc-validation.md](../amendments/pgarbor-exec-08-guc-validation.md) | exec-08: validation of stored GUC settings |
| [pgarbor-exec-09-recursive-cte-streaming.md](../amendments/pgarbor-exec-09-recursive-cte-streaming.md) | exec-09: incremental recursive CTE state |
| [pgarbor-exec-10-plpgsql-and-sql-functions.md](../amendments/pgarbor-exec-10-plpgsql-and-sql-functions.md) | pgarbor-exec amendment: SQL functions, PL/pgSQL, DO and CALL execution |
| [pgarbor-exec-11-partition-routing.md](../amendments/pgarbor-exec-11-partition-routing.md) | pgarbor-exec amendment: tuple routing and partition constraints |
| [pgarbor-exec-12-transaction-deferrable.md](../amendments/pgarbor-exec-12-transaction-deferrable.md) | Live transaction deferrability in current_setting |
| [pgarbor-exec-13-index-delete.md](../amendments/pgarbor-exec-13-index-delete.md) | Deleting index entries without reading their previous values |
| [pgarbor-exec-after-role.md](../amendments/pgarbor-exec-after-role.md) | pgarbor-exec: role of queued AFTER triggers |
| [pgarbor-exec-after-trigger-slots.md](../amendments/pgarbor-exec-after-trigger-slots.md) | pgarbor-exec: AFTER ROW triggers pin the pages of their rows |
| [pgarbor-exec-backend-role.md](../amendments/pgarbor-exec-backend-role.md) | pgarbor-exec: `EngineServices::backend_role` |
| [pgarbor-exec-built-entries.md](../amendments/pgarbor-exec-built-entries.md) | pgarbor-exec: entries written by an index build are marked |
| [pgarbor-exec-column-collation.md](../amendments/pgarbor-exec-column-collation.md) | pgarbor-exec: `ColDesc::collation` |
| [pgarbor-exec-cte-stream-rows.md](../amendments/pgarbor-exec-cte-stream-rows.md) | pgarbor-exec: `RowSource::stream_rows` |
| [pgarbor-exec-current-keys.md](../amendments/pgarbor-exec-current-keys.md) | Unique keys are looked up as of now |
| [pgarbor-exec-cursor-execution.md](../amendments/pgarbor-exec-cursor-execution.md) | pgarbor-exec: cursors run as their rows are fetched |
| [pgarbor-exec-ddl-snapshot.md](../amendments/pgarbor-exec-ddl-snapshot.md) | DDL works on the rows committed when it has its lock |
| [pgarbor-exec-dead-row-horizon.md](../amendments/pgarbor-exec-dead-row-horizon.md) | pgarbor-exec: how long dead rows stay |
| [pgarbor-exec-deferred-constraints.md](../amendments/pgarbor-exec-deferred-constraints.md) | Deferred constraints and AFTER events |
| [pgarbor-exec-explain-space.md](../amendments/pgarbor-exec-explain-space.md) | plan / exec: sort methods, hash tables and kept rows in EXPLAIN ANALYZE |
| [pgarbor-exec-explicit-no-key-update.md](../amendments/pgarbor-exec-explicit-no-key-update.md) | Amendment: explicit NO KEY UPDATE writes |
| [pgarbor-exec-function-rights.md](../amendments/pgarbor-exec-function-rights.md) | pgarbor-exec: EXECUTE at the start of a plan, `lastval` with its sequence |
| [pgarbor-exec-guc-check-reset.md](../amendments/pgarbor-exec-guc-check-reset.md) | `GucAccess::check_reset` |
| [pgarbor-exec-guc-outlives-local.md](../amendments/pgarbor-exec-guc-outlives-local.md) | Amendment: GucAccess::set_outlives_local |
| [pgarbor-exec-guc-reset-value.md](../amendments/pgarbor-exec-guc-reset-value.md) | Procedural `RESET ROLE` |
| [pgarbor-exec-index-key-checks.md](../amendments/pgarbor-exec-index-key-checks.md) | pgarbor-exec: `IndexDesc::checks` |
| [pgarbor-exec-latest-read.md](../amendments/pgarbor-exec-latest-read.md) | pgarbor-exec / pgarbor-core: latest-snapshot reads for referential integrity |
| [pgarbor-exec-merge-epq.md](../amendments/pgarbor-exec-merge-epq.md) | pgarbor-plan/pgarbor-exec amendment: MERGE EvalPlanQual under READ COMMITTED |
| [pgarbor-exec-merge-wco-rls.md](../amendments/pgarbor-exec-merge-wco-rls.md) | pgarbor-exec amendment: MERGE execution, WCO enforcement, RLS activation |
| [pgarbor-exec-names-of-now.md](../amendments/pgarbor-exec-names-of-now.md) | Names of now under a transaction snapshot |
| [pgarbor-exec-plpgsql-analysis.md](../amendments/pgarbor-exec-plpgsql-analysis.md) | pgarbor-exec: PL/pgSQL analysis settings |
| [pgarbor-exec-recheck-members.md](../amendments/pgarbor-exec-recheck-members.md) | pgarbor-exec: changed rows of partitions and inheritance children |
| [pgarbor-exec-restarted-statement-names.md](../amendments/pgarbor-exec-restarted-statement-names.md) | pgarbor-exec: what a restarted statement named |
| [pgarbor-exec-routed-generated-columns.md](../amendments/pgarbor-exec-routed-generated-columns.md) | Amendment: stored generation expressions on a routed relation |
| [pgarbor-exec-routine-settings.md](../amendments/pgarbor-exec-routine-settings.md) | pgarbor-exec: `GucAccess::routine_setting` |
| [pgarbor-exec-routine-statement-snapshots.md](../amendments/pgarbor-exec-routine-statement-snapshots.md) | Statements of a routine have their own snapshot |
| [pgarbor-exec-schema-change-locks.md](../amendments/pgarbor-exec-schema-change-locks.md) | pgarbor-exec: schema changes take PostgreSQL's table locks |
| [pgarbor-exec-self-modified-rows.md](../amendments/pgarbor-exec-self-modified-rows.md) | pgarbor-exec / pgarbor-core: rows written by a nested command |
| [pgarbor-exec-session-relation-locks.md](../amendments/pgarbor-exec-session-relation-locks.md) | Amendment: table locks held by the session |
| [pgarbor-exec-set-transaction.md](../amendments/pgarbor-exec-set-transaction.md) | pgarbor-exec: SET TRANSACTION from procedural code |
| [pgarbor-exec-spi-prepared.md](../amendments/pgarbor-exec-spi-prepared.md) | pgarbor-exec: prepared statements from procedural code |
| [pgarbor-exec-statement-snapshot.md](../amendments/pgarbor-exec-statement-snapshot.md) | Statement read view (issue #87) |
| [pgarbor-exec-temp-writes.md](../amendments/pgarbor-exec-temp-writes.md) | pgarbor-exec / pgarbor-core: writes to temporary relations in read-only transactions |
| [pgarbor-exec-txn-control.md](../amendments/pgarbor-exec-txn-control.md) | pgarbor-exec: transaction control in procedural code |
| [pgarbor-plpgsql-cursor-listing.md](../amendments/pgarbor-plpgsql-cursor-listing.md) | PL/pgSQL cursors in pg_cursors |
| [pgarbor-row-streaming.md](../amendments/pgarbor-row-streaming.md) | Rows of a running query (pgarbor, pgarbor-exec, pgarbor-wire) |
| [security-barrier-over-trigger-view.md](../amendments/security-barrier-over-trigger-view.md) | Security barrier view over a view with triggers or rules |
| [triggers-01.md](../amendments/triggers-01.md) | triggers-01: catalog, IR and executor surface of triggers |
| [triggers-02-partition-ri-triggers.md](../amendments/triggers-02-partition-ri-triggers.md) | triggers-02: referential-integrity trigger state per partition |
| [w1b-050-explain-rows-removed-by-filter.md](../amendments/w1b-050-explain-rows-removed-by-filter.md) | Amendment: EXPLAIN ANALYZE `Rows Removed by Filter` |
| [w2a-013-binary-cursor.md](../amendments/w2a-013-binary-cursor.md) | Binary SQL cursors (DECLARE ... BINARY CURSOR) |
| [w2a-check-rebound-in-children.md](../amendments/w2a-check-rebound-in-children.md) | ConstraintSpec carries the CHECK as bound in each descendant |

### pgarbor-plan

Count: **59**

| Amendment | Title |
| --- | --- |
| [p22-cte-frame-index.md](../amendments/p22-cte-frame-index.md) | CTE references record their WITH frame |
| [pgarbor-plan-02-btree-strategy-and-hash-support.md](../amendments/pgarbor-plan-02-btree-strategy-and-hash-support.md) | Amendment request pgarbor-plan-02: btree strategy and hash support metadata for the planner |
| [pgarbor-plan-04-query-level-parentage.md](../amendments/pgarbor-plan-04-query-level-parentage.md) | plan-04: retain query parentage for LATERAL references |
| [pgarbor-plan-05-inherit-scans.md](../amendments/pgarbor-plan-05-inherit-scans.md) | pgarbor-plan amendment: inheritance and partition scans |
| [pgarbor-plan-bind-ctes.md](../amendments/pgarbor-plan-bind-ctes.md) | pgarbor-plan, pgarbor-exec: WITH queries that read outer columns |
| [pgarbor-plan-cte-scan-alias.md](../amendments/pgarbor-plan-cte-scan-alias.md) | pgarbor-plan: scans of WITH queries carry their alias |
| [pgarbor-plan-explain-io-config.md](../amendments/pgarbor-plan-explain-io-config.md) | Deparsed constants are printed with the session's output settings |
| [pgarbor-plan-explain-session.md](../amendments/pgarbor-plan-explain-session.md) | EXPLAIN of session planner settings |
| [pgarbor-plan-hash-memory.md](../amendments/pgarbor-plan-hash-memory.md) | plan / exec: memory of hashed grouping in EXPLAIN ANALYZE |
| [pgarbor-plan-index-conditions.md](../amendments/pgarbor-plan-index-conditions.md) | plan / exec: every condition on an index, and combined bitmaps |
| [pgarbor-plan-index-matching.md](../amendments/pgarbor-plan-index-matching.md) | pgarbor-plan: btree matching of partial, expression-key and array conditions |
| [pgarbor-plan-index-only-scan.md](../amendments/pgarbor-plan-index-only-scan.md) | Index-only scans |
| [pgarbor-plan-inline-functions.md](../amendments/pgarbor-plan-inline-functions.md) | sql / plan / exec: SQL functions inlined by the planner |
| [pgarbor-plan-insert-supplied-checks.md](../amendments/pgarbor-plan-insert-supplied-checks.md) | pgarbor-plan: InsertSpec.supplied_checks |
| [pgarbor-plan-keyeq-isnull.md](../amendments/pgarbor-plan-keyeq-isnull.md) | pgarbor-plan: `KeyEq::IsNull` |
| [pgarbor-plan-live-sizes.md](../amendments/pgarbor-plan-live-sizes.md) | Live table sizes for the planner |
| [pgarbor-plan-lock-inherited-rows.md](../amendments/pgarbor-plan-lock-inherited-rows.md) | plan / exec: row locks on partitioned and inherited tables |
| [pgarbor-plan-lock-sub-selects.md](../amendments/pgarbor-plan-lock-sub-selects.md) | plan / exec: row locks of sub-selects and views |
| [pgarbor-plan-lookup-joins.md](../amendments/pgarbor-plan-lookup-joins.md) | Nested loops with a look-up are chosen by cost |
| [pgarbor-plan-merge-tuples.md](../amendments/pgarbor-plan-merge-tuples.md) | pgarbor-plan: MERGE tuple counts |
| [pgarbor-plan-merge-wco.md](../amendments/pgarbor-plan-merge-wco.md) | pgarbor-plan amendment: MERGE planning and WITH CHECK OPTIONs |
| [pgarbor-plan-method-index-search.md](../amendments/pgarbor-plan-method-index-search.md) | Row-by-row scans of hash, GiST and SP-GiST indexes |
| [pgarbor-plan-narrow-rows.md](../amendments/pgarbor-plan-narrow-rows.md) | Rows are cut down to the columns read above them |
| [pgarbor-plan-parallel.md](../amendments/pgarbor-plan-parallel.md) | Parallel plans run in threads |
| [pgarbor-plan-partitioned-tables.md](../amendments/pgarbor-plan-partitioned-tables.md) | pgarbor-plan / exec: partitioned tables a plan reads |
| [pgarbor-plan-partitionwise-aggregate.md](../amendments/pgarbor-plan-partitionwise-aggregate.md) | pgarbor-plan / pgarbor-exec: partial aggregation over partitions |
| [pgarbor-plan-paths.md](../amendments/pgarbor-plan-paths.md) | pgarbor-plan: plans are chosen from paths |
| [pgarbor-plan-returning-routed.md](../amendments/pgarbor-plan-returning-routed.md) | pgarbor-plan: `ModifyTableNode::returning_routed_system` |
| [pgarbor-plan-rollups.md](../amendments/pgarbor-plan-rollups.md) | pgarbor-plan: grouping sets are planned as rollups |
| [pgarbor-plan-run-time-pruning.md](../amendments/pgarbor-plan-run-time-pruning.md) | pgarbor-plan: run-time partition pruning |
| [pgarbor-plan-scan-select-acl.md](../amendments/pgarbor-plan-scan-select-acl.md) | plan: `TableRef::select_acl` |
| [pgarbor-plan-tid-range.md](../amendments/pgarbor-plan-tid-range.md) | A Tid Range Scan reads its range |
| [pgarbor-plan-tid-scan.md](../amendments/pgarbor-plan-tid-scan.md) | plan / exec: Tid Scan and Tid Range Scan |
| [pgarbor-plan-trigger-actuals.md](../amendments/pgarbor-plan-trigger-actuals.md) | plan / exec: triggers in EXPLAIN ANALYZE |
| [pgarbor-plan-unscanned-relations.md](../amendments/pgarbor-plan-unscanned-relations.md) | Privileges of removed scans |
| [pgarbor-plan-view-access.md](../amendments/pgarbor-plan-view-access.md) | pgarbor-plan / pgarbor-sql: view privileges |
| [pgarbor-plan-wanted-rows.md](../amendments/pgarbor-plan-wanted-rows.md) | pgarbor-plan: what is wanted of the rows of a scan |
| [pgarbor-plan-window-frame-form.md](../amendments/pgarbor-plan-window-frame-form.md) | sql / plan: the way a window frame was written |
| [pgarbor-plan-window-run-condition.md](../amendments/pgarbor-plan-window-run-condition.md) | pgarbor-plan: window run conditions and incremental sort |
| [pgarbor-unscanned-privileges.md](../amendments/pgarbor-unscanned-privileges.md) | Privileges that no scan checks |
| [plan-carried-compression.md](../amendments/plan-carried-compression.md) | pgarbor-plan: values that keep their compression method |
| [plan-ctid-slot.md](../amendments/plan-ctid-slot.md) | Plan, exec, types: the row identity slot is a `ctid` |
| [plan-gating-filter.md](../amendments/plan-gating-filter.md) | Gating filters |
| [plan-group-by-costs.md](../amendments/plan-group-by-costs.md) | plan: grouping by cost, resjunk columns in EXPLAIN VERBOSE |
| [plan-join-methods.md](../amendments/plan-join-methods.md) | Joins are chosen by cost, and `Memoize` |
| [plan-parallel-append.md](../amendments/plan-parallel-append.md) | pgarbor-plan: parallel Append |
| [plan-partition-pruning.md](../amendments/plan-partition-pruning.md) | Partitions without matching rows are not scanned |
| [plan-partitionwise-append.md](../amendments/plan-partitionwise-append.md) | pgarbor-plan: partitionwise aggregate Append |
| [plan-pg187-optimizer-port.md](../amendments/plan-pg187-optimizer-port.md) | Plan: PostgreSQL 18.7 optimizer upper pathification port (RFC 001) |
| [plan-placeholders.md](../amendments/plan-placeholders.md) | pgarbor-plan: values of merged sub-queries (PG `PlaceHolderVar`) |
| [plan-scan-costs.md](../amendments/plan-scan-costs.md) | plan / exec: statistics and costs for scans of one table |
| [plan-self-join-elimination.md](../amendments/plan-self-join-elimination.md) | plan: `PlanOptions::enable_self_join_elimination` |
| [plan-tablesample.md](../amendments/plan-tablesample.md) | TABLESAMPLE scans |
| [plan-unscanned-privileges.md](../amendments/plan-unscanned-privileges.md) | `Plan::unscanned`: privileges on relations the plan does not scan |
| [plan-virtual-scan-columns.md](../amendments/plan-virtual-scan-columns.md) | Plan: `TableRef::select_cols` |
| [w1a-033-aggspec-sort-orders.md](../amendments/w1a-033-aggspec-sort-orders.md) | w1a-033 — WITHIN GROUP sort order in AggSpec; own-name role references |
| [w1a-033-transform-null-equals.md](../amendments/w1a-033-transform-null-equals.md) | w1a-033 — transform_null_equals in the binder |
| [w6c-subplan-display-num.md](../amendments/w6c-subplan-display-num.md) | Contract amendment: `SubPlanDef::plan_num` |
| [w8-group-key-sequence.md](../amendments/w8-group-key-sequence.md) | `AggregateNode::key_order` |

### pgarbor-core

Count: **49**

| Amendment | Title |
| --- | --- |
| [core-group-commit.md](../amendments/core-group-commit.md) | core: group commit with frozen private pages |
| [core-logical-replication.md](../amendments/core-logical-replication.md) | core: bidirectional logical replication (`pgoutput`) |
| [core-page-layout.md](../amendments/core-page-layout.md) | Core, exec: slots follow how many tuples fit a heap page |
| [core-page-space.md](../amendments/core-page-space.md) | Core, exec: room per heap page, its reuse, and pruning |
| [core-sequence-deferred-persist.md](../amendments/core-sequence-deferred-persist.md) | core: deferred sequence ceiling persistence |
| [core-spectoken.md](../amendments/core-spectoken.md) | Speculative insertion tokens |
| [core-synchronous-commit-off.md](../amendments/core-synchronous-commit-off.md) | core: `synchronous_commit=off` deferred durability barrier (`S1`) |
| [core-uncommitted-announcements.md](../amendments/core-uncommitted-announcements.md) | pgarbor-core: announcing uncommitted items |
| [core-vacuum-horizon-v2.md](../amendments/core-vacuum-horizon-v2.md) | Core, exec: per-`xid` dead-version buckets in `heap_space` |
| [core-vacuum-horizon.md](../amendments/core-vacuum-horizon.md) | Core, exec: VACUUM decides row by row which dead rows a snapshot may see |
| [core-vacuum-room.md](../amendments/core-vacuum-room.md) | core: VACUUM records room whoever else is active |
| [core-xid-horizon.md](../amendments/core-xid-horizon.md) | core, branches, catalog: the transaction id horizon of a file |
| [pgarbor-autovacuum.md](../amendments/pgarbor-autovacuum.md) | Autovacuum |
| [pgarbor-core-01-id-allocation.md](../amendments/pgarbor-core-01-id-allocation.md) | Amendment request pgarbor-core-01: non-transactional OID / row-id allocation |
| [pgarbor-core-02-sessions-databases-branch-scope.md](../amendments/pgarbor-core-02-sessions-databases-branch-scope.md) | Amendment request pgarbor-core-02: session binding, logical databases, branch-scoped diagnostics |
| [pgarbor-core-03-reused-key-lock-outcomes.md](../amendments/pgarbor-core-03-reused-key-lock-outcomes.md) | pgarbor-core-03: reused locks still report committed changes |
| [pgarbor-core-04-internal-subtransactions.md](../amendments/pgarbor-core-04-internal-subtransactions.md) | pgarbor-core amendment: internal subtransactions |
| [pgarbor-core-05-shared-catalog-tree.md](../amendments/pgarbor-core-05-shared-catalog-tree.md) | pgarbor-core amendment 05: the shared-catalog tree |
| [pgarbor-core-activity-query-id.md](../amendments/pgarbor-core-activity-query-id.md) | pgarbor-core: Activity.query_id |
| [pgarbor-core-branch-apply-sequences.md](../amendments/pgarbor-core-branch-apply-sequences.md) | Atomic sequence reconciliation during branch apply |
| [pgarbor-core-branch-head-read.md](../amendments/pgarbor-core-branch-head-read.md) | pgarbor-core: `BranchHead` is a `KvRead` |
| [pgarbor-core-branch-live-state.md](../amendments/pgarbor-core-branch-live-state.md) | Branch operations on an open database: exact sequence state, branch-scoped sessions |
| [pgarbor-core-concurrent-index.md](../amendments/pgarbor-core-concurrent-index.md) | core / branches: what a concurrent index build waits for and reads |
| [pgarbor-core-copy-progress.md](../amendments/pgarbor-core-copy-progress.md) | Amendment: COPY progress for `pg_stat_progress_copy` |
| [pgarbor-core-create-database.md](../amendments/pgarbor-core-create-database.md) | pgarbor-core / branches / catalog / exec: CREATE DATABASE and DROP DATABASE |
| [pgarbor-core-exported-snapshots.md](../amendments/pgarbor-core-exported-snapshots.md) | Exported snapshots |
| [pgarbor-core-head-shared-kv.md](../amendments/pgarbor-core-head-shared-kv.md) | pgarbor-core: BranchHead reads the shared catalog |
| [pgarbor-core-internal-session-interrupts.md](../amendments/pgarbor-core-internal-session-interrupts.md) | Internal session interrupts and safe snapshot waits |
| [pgarbor-core-later-catalog.md](../amendments/pgarbor-core-later-catalog.md) | pgarbor-core: the catalog of a transaction that keeps its snapshot |
| [pgarbor-core-lock-rows.md](../amendments/pgarbor-core-lock-rows.md) | pgarbor-core: `pg_locks` rows |
| [pgarbor-core-moved-rows.md](../amendments/pgarbor-core-moved-rows.md) | pgarbor-core / pgarbor-exec: rows that went to another partition |
| [pgarbor-core-new-storage.md](../amendments/pgarbor-core-new-storage.md) | core / exec: storage made by the current subtransaction |
| [pgarbor-core-passing-statement.md](../amendments/pgarbor-core-passing-statement.md) | pgarbor-core / pgarbor-exec / pgarbor: statements without a transaction snapshot |
| [pgarbor-core-pinned-snapshot.md](../amendments/pgarbor-core-pinned-snapshot.md) | pgarbor-core / pgarbor-exec: pinned statement snapshot |
| [pgarbor-core-portal-snapshot.md](../amendments/pgarbor-core-portal-snapshot.md) | pgarbor-core / pgarbor-exec: pinned read views |
| [pgarbor-core-replaced-versions.md](../amendments/pgarbor-core-replaced-versions.md) | Row marks tell whether a replaced version kept its key |
| [pgarbor-core-sequence-reservation-revocation.md](../amendments/pgarbor-core-sequence-reservation-revocation.md) | pgarbor-core: branch apply revokes session sequence reservations |
| [pgarbor-core-session-authenticated-role.md](../amendments/pgarbor-core-session-authenticated-role.md) | Sessions remember the role that logged in |
| [pgarbor-core-session-numbers.md](../amendments/pgarbor-core-session-numbers.md) | pgarbor-core: choosing a session's number |
| [pgarbor-core-session-server-address.md](../amendments/pgarbor-core-session-server-address.md) | Session server address |
| [pgarbor-core-soft-deadlocks.md](../amendments/pgarbor-core-soft-deadlocks.md) | pgarbor-core: soft deadlocks |
| [pgarbor-core-ssi-architecture-note.md](../amendments/pgarbor-core-ssi-architecture-note.md) | pgarbor-core: SERIALIZABLE note in ARCHITECTURE |
| [pgarbor-core-ssi-reader-reclamation.md](../amendments/pgarbor-core-ssi-reader-reclamation.md) | SSI reader reclamation |
| [pgarbor-core-ssi-unordered-indexes.md](../amendments/pgarbor-core-ssi-unordered-indexes.md) | Serializable reads of indexes that are not searched by key range |
| [pgarbor-core-two-phase.md](../amendments/pgarbor-core-two-phase.md) | Two-phase commit |
| [pgarbor-core-xid-commit-seq.md](../amendments/pgarbor-core-xid-commit-seq.md) | Snapshot of in-flight ids |
| [pgarbor-restart-01.md](../amendments/pgarbor-restart-01.md) | pgarbor-restart-01: a statement that is run again leaves nothing behind |
| [pgarbor-subtransaction-state.md](../amendments/pgarbor-subtransaction-state.md) | pgarbor-core / pgarbor-exec / pgarbor: what a subtransaction takes along |
| [vacuum-snapshot-room.md](../amendments/vacuum-snapshot-room.md) | Reuse heap space while snapshots overlap |

### pgarbor-types

Count: **31**

| Amendment | Title |
| --- | --- |
| [p19-small-d-datetime-views.md](../amendments/p19-small-d-datetime-views.md) | p19-small-d: session output settings in printed views, unchecked local-time conversion |
| [pgarbor-large-objects.md](../amendments/pgarbor-large-objects.md) | Large objects |
| [pgarbor-types-01-regex-engine.md](../amendments/pgarbor-types-01-regex-engine.md) | Amendment request pgarbor-types-01: regular-expression engine for PostgreSQL ARE semantics |
| [pgarbor-types-02-error-context.md](../amendments/pgarbor-types-02-error-context.md) | Amendment request pgarbor-types-02: `PgError.context` field (CONTEXT error field) |
| [pgarbor-types-03-datum-variants.md](../amendments/pgarbor-types-03-datum-variants.md) | Amendment request pgarbor-types-03: additional `Datum` variants for the remaining PG18 base types |
| [pgarbor-types-04-timezone-data.md](../amendments/pgarbor-types-04-timezone-data.md) | Amendment request pgarbor-types-04: IANA time zone rules (tzdata) |
| [pgarbor-types-05-json-depth-safety.md](../amendments/pgarbor-types-05-json-depth-safety.md) | pgarbor-types-05: bound parsed JSON trees for safe consumption |
| [pgarbor-types-06-network-datum.md](../amendments/pgarbor-types-06-network-datum.md) | Amendment pgarbor-types-06: `Datum` variants for network address types |
| [pgarbor-types-07-embedded-tzdata.md](../amendments/pgarbor-types-07-embedded-tzdata.md) | Amendment pgarbor-types-07: embedded time zone rules |
| [pgarbor-types-08-tzdata-2026f.md](../amendments/pgarbor-types-08-tzdata-2026f.md) | Amendment pgarbor-types-08: embedded tzdata 2026f |
| [pgarbor-types-array-relabel.md](../amendments/pgarbor-types-array-relabel.md) | pgarbor-types: `CastStep::Relabel` on arrays |
| [pgarbor-types-attribute-versions.md](../amendments/pgarbor-types-attribute-versions.md) | pgarbor-types: attribute versions, and composite values that say with which they were made |
| [pgarbor-types-enum-uncommitted-label.md](../amendments/pgarbor-types-enum-uncommitted-label.md) | pgarbor-types / pgarbor-catalog: uncommitted enum labels |
| [pgarbor-types-geometric.md](../amendments/pgarbor-types-geometric.md) | pgarbor-types: geometric values |
| [pgarbor-types-icu-collations.md](../amendments/pgarbor-types-icu-collations.md) | Amendment: ICU collations |
| [pgarbor-types-icu-initcap.md](../amendments/pgarbor-types-icu-initcap.md) | pgarbor-types: word boundaries and general categories for initcap under ICU |
| [pgarbor-types-max-stack-depth.md](../amendments/pgarbor-types-max-stack-depth.md) | Amendment: session `max_stack_depth` in the I/O settings |
| [pgarbor-types-named-record-shapes.md](../amendments/pgarbor-types-named-record-shapes.md) | pgarbor-types: named anonymous record shapes |
| [pgarbor-types-p17-input.md](../amendments/pgarbor-types-p17-input.md) | Amendment: type input and casts that differ (p17-types-input) |
| [pgarbor-types-p20-small-d-dyntz.md](../amendments/pgarbor-types-p20-small-d-dyntz.md) | pgarbor-types: dynamic time zone abbreviations in to_timestamp |
| [pgarbor-types-record-shapes.md](../amendments/pgarbor-types-record-shapes.md) | pgarbor-types: anonymous record shapes belong to the session |
| [pgarbor-types-rowtype-inherits.md](../amendments/pgarbor-types-rowtype-inherits.md) | TypeEnv::rowtype_inherits |
| [pgarbor-types-ts-dictionary.md](../amendments/pgarbor-types-ts-dictionary.md) | pgarbor-types: one text search dictionary implementation |
| [pgarbor-types-tsearch.md](../amendments/pgarbor-types-tsearch.md) | pgarbor-types: text search values and runtime (fts-core) |
| [pgarbor-types-unicode-normalization.md](../amendments/pgarbor-types-unicode-normalization.md) | pgarbor-types: `unicode-normalization` dependency |
| [pgarbor-types-user-casts.md](../amendments/pgarbor-types-user-casts.md) | pgarbor-types: casts through user functions |
| [pgarbor-types-xid-not-orderable.md](../amendments/pgarbor-types-xid-not-orderable.md) | pgarbor-types: xid and cid are not orderable |
| [pgarbor-types-zone-and-float-text.md](../amendments/pgarbor-types-zone-and-float-text.md) | pgarbor-types: zone words and float output |
| [pgarbor-xml-table-typed-xpath-values.md](../amendments/pgarbor-xml-table-typed-xpath-values.md) | Typed XMLTABLE XPath values |
| [types-composite-to-record-relabel.md](../amendments/types-composite-to-record-relabel.md) | types: composite → record is a relabel |
| [types-type-env-knows-roles.md](../amendments/types-type-env-knows-roles.md) | types: TypeEnv::knows_roles |

### pgarbor-cli

Count: **30**

| Amendment | Title |
| --- | --- |
| [cli-completion-values.md](../amendments/cli-completion-values.md) | Amendment: completion of branch names and .pga files, configuration file, startup file |
| [cli-completions-man.md](../amendments/cli-completions-man.md) | Amendment: shell completions and man pages |
| [cli-dropin-config.md](../amendments/cli-dropin-config.md) | Amendment: cli-dropin-config (drop-in `postgres` / `initdb`, config files, `ALTER SYSTEM`, `pg_hba.conf`) |
| [cli-help-examples-tree.md](../amendments/cli-help-examples-tree.md) | Amendment: help examples, first-run guide, next-step lines, branch tree |
| [cli-sugar-tools.md](../amendments/cli-sugar-tools.md) | Amendment: shell and exec extras (issue 146) |
| [pgarbor-cli-01-libc-for-signals.md](../amendments/pgarbor-cli-01-libc-for-signals.md) | pgarbor-cli-01: SIGTERM/SIGINT handling without the `libc` crate |
| [pgarbor-cli-02-reviewed-roundtrip.md](../amendments/pgarbor-cli-02-reviewed-roundtrip.md) | CLI import and conservative table dump |
| [pgarbor-cli-03-serve-control-and-dump-refusal.md](../amendments/pgarbor-cli-03-serve-control-and-dump-refusal.md) | pgarbor-cli-03: serve control publication, dump FK ordering and refusal |
| [pgarbor-cli-branch-errors.md](../amendments/pgarbor-cli-branch-errors.md) | pgarbor-cli: branch errors say what to do next |
| [pgarbor-cli-branch-list-served.md](../amendments/pgarbor-cli-branch-list-served.md) | pgarbor-cli: branch list shows AGE and SERVED |
| [pgarbor-cli-color.md](../amendments/pgarbor-cli-color.md) | Amendment: pgarbor-cli color, progress and the `--color` flag (unit p17-sugar-color, issue 146) |
| [pgarbor-cli-dashboard.md](../amendments/pgarbor-cli-dashboard.md) | CLI amendment — local dashboard |
| [pgarbor-cli-display-options.md](../amendments/pgarbor-cli-display-options.md) | Amendment: shell display options (\pset, \x auto, \a, \t, pager) |
| [pgarbor-cli-dump-copy.md](../amendments/pgarbor-cli-dump-copy.md) | pgarbor-cli: `dump --copy` |
| [pgarbor-cli-dump-omitted-references.md](../amendments/pgarbor-cli-dump-omitted-references.md) | Dump refuses stored references to omitted relations |
| [pgarbor-cli-dump-rights.md](../amendments/pgarbor-cli-dump-rights.md) | CLI-26 dump: rights, comments and foreign objects |
| [pgarbor-cli-dump-types-views.md](../amendments/pgarbor-cli-dump-types-views.md) | pgarbor-cli: dumping user types and views |
| [pgarbor-cli-error-context-copy-data.md](../amendments/pgarbor-cli-error-context-copy-data.md) | pgarbor-cli: CONTEXT and COPY data in JSON reports |
| [pgarbor-cli-help-descriptions.md](../amendments/pgarbor-cli-help-descriptions.md) | pgarbor-cli: help descriptions for every subcommand |
| [pgarbor-cli-live-branch-commands.md](../amendments/pgarbor-cli-live-branch-commands.md) | pgarbor-cli: branch commands on a served database |
| [pgarbor-cli-psql-format.md](../amendments/pgarbor-cli-psql-format.md) | pgarbor-cli: psql output formats (s2-psql-format) |
| [pgarbor-cli-psql-meta.md](../amendments/pgarbor-cli-psql-meta.md) | pgarbor-cli: psql backslash commands in the shell (CLI-09) |
| [pgarbor-cli-psql-send.md](../amendments/pgarbor-cli-psql-send.md) | pgarbor-cli: psql send commands (`\g`, `\gx`, `\gset`, `\gexec`) |
| [pgarbor-cli-served-exec-branch.md](../amendments/pgarbor-cli-served-exec-branch.md) | pgarbor-cli: branch selection for `branch exec` on a served database |
| [pgarbor-cli-served-schema-diff.md](../amendments/pgarbor-cli-served-schema-diff.md) | Served schema diff and list status |
| [pgarbor-cli-shell-line-editor.md](../amendments/pgarbor-cli-shell-line-editor.md) | pgarbor-cli: line editing in the interactive shell |
| [pgarbor-cli-shell-psql-bytes.md](../amendments/pgarbor-cli-shell-psql-bytes.md) | Amendment: the shell reading a pipe, `-f` or `-c` prints and exits as psql does |
| [pgarbor-cli-shell-psql-flags.md](../amendments/pgarbor-cli-shell-psql-flags.md) | pgarbor-cli: psql command-line flags for `pgarbor shell` |
| [pgarbor-cli-sugar-suggest.md](../amendments/pgarbor-cli-sugar-suggest.md) | pgarbor-cli: did-you-mean and caret extras (issue 146) |
| [pr-urgent-shell-connect-stops-script.md](../amendments/pr-urgent-shell-connect-stops-script.md) | Amendment: a failed `\c` ends a script, as psql does |

### pgarbor-wire

Count: **18**

| Amendment | Title |
| --- | --- |
| [pgarbor-server-settings.md](../amendments/pgarbor-server-settings.md) | Server settings |
| [pgarbor-wire-01-copy-channel-and-streaming.md](../amendments/pgarbor-wire-01-copy-channel-and-streaming.md) | pgarbor-wire-01: COPY plumbing the wire layer cannot express with the frozen API |
| [pgarbor-wire-02-protocol-3-2-native.md](../amendments/pgarbor-wire-02-protocol-3-2-native.md) | pgarbor-wire-02: speak protocol 3.2 natively (deviation from ARCHITECTURE section 12) |
| [pgarbor-wire-03-stale-socket.md](../amendments/pgarbor-wire-03-stale-socket.md) | WIR-18 Unix socket recovery during bind |
| [pgarbor-wire-04-socket-cleanup.md](../amendments/pgarbor-wire-04-socket-cleanup.md) | WIR-18 and WIR-19 listener lifetime |
| [pgarbor-wire-05-copy-start-hook.md](../amendments/pgarbor-wire-05-copy-start-hook.md) | pgarbor-wire-05: COPY start hook and wire channel install |
| [pgarbor-wire-06-copy-notices-and-sync.md](../amendments/pgarbor-wire-06-copy-notices-and-sync.md) | pgarbor-wire-06: COPY notices in order, and loss of protocol synchronization |
| [pgarbor-wire-06-listener-branch-identity.md](../amendments/pgarbor-wire-06-listener-branch-identity.md) | pgarbor-wire, pgarbor, pgarbor-cli: listeners are bound to a branch identity |
| [pgarbor-wire-07-required-tls.md](../amendments/pgarbor-wire-07-required-tls.md) | WIRE-13 · encrypted TCP listeners |
| [pgarbor-wire-08-client-certificates.md](../amendments/pgarbor-wire-08-client-certificates.md) | WIRE-14 · client certificates |
| [pgarbor-wire-09-scram-channel-binding.md](../amendments/pgarbor-wire-09-scram-channel-binding.md) | WIRE-15 · SCRAM channel binding |
| [pgarbor-wire-10-client-revocation.md](../amendments/pgarbor-wire-10-client-revocation.md) | WIRE-16 · client certificate revocation |
| [pgarbor-wire-11-session-tls-stats.md](../amendments/pgarbor-wire-11-session-tls-stats.md) | WIRE-17 · live TLS statistics |
| [pgarbor-wire-12-host-authentication.md](../amendments/pgarbor-wire-12-host-authentication.md) | WIRE-18 · host authentication rules |
| [pgarbor-wire-fastpath.md](../amendments/pgarbor-wire-fastpath.md) | pgarbor-wire: the fast-path FunctionCall message |
| [wire-logical-repl-01.md](../amendments/wire-logical-repl-01.md) | wire-logical-repl-01: PG v3 Wire Logical Replication (`replication=database` + `pgoutput`) |
| [wire-standby-replication.md](../amendments/wire-standby-replication.md) | Amendment: wire-standby-replication |
| [wire-tls.md](../amendments/wire-tls.md) | Amendment: wire-tls (WIRE-13 TLS encryption, client-cert CA verification, `pg_stat_ssl`) |

### pgarbor-storage

Count: **13**

| Amendment | Title |
| --- | --- |
| [pgarbor-storage-01-root-resolver.md](../amendments/pgarbor-storage-01-root-resolver.md) | Amendment request pgarbor-storage-01: `RootResolver` for roots embedded in directory values |
| [pgarbor-storage-02-vfs-and-lock-io.md](../amendments/pgarbor-storage-02-vfs-and-lock-io.md) | Amendment request pgarbor-storage-02: `Vfs` trait and lock methods on `FileIo` |
| [pgarbor-storage-03-safe-publication-and-recovery.md](../amendments/pgarbor-storage-03-safe-publication-and-recovery.md) | Storage 03: exclusive temporary ownership, publication, identity, address limits |
| [pgarbor-storage-04-macos-durability-and-noreplace.md](../amendments/pgarbor-storage-04-macos-durability-and-noreplace.md) | Storage 04: macOS durability, atomic no-replace publication, sync ordering, and Unix socket path portability |
| [pgarbor-storage-04-macos-publication.md](../amendments/pgarbor-storage-04-macos-publication.md) | Storage 04 — exclusive export publication on macOS |
| [pgarbor-storage-builtin-families.md](../amendments/pgarbor-storage-builtin-families.md) | Stored copies of built-in operator families |
| [pgarbor-storage-long-keys.md](../amendments/pgarbor-storage-long-keys.md) | Keys longer than a tree node takes |
| [storage-backup-archive.md](../amendments/storage-backup-archive.md) | Amendment: storage backup, `.pgarc` archive segments, and PITR |
| [storage-batched-delete-and-splice.md](../amendments/storage-batched-delete-and-splice.md) | storage: single-pass batched delete, subtree-drop range delete, and right-edge subtree splice |
| [storage-encryption-at-rest-v2.md](../amendments/storage-encryption-at-rest-v2.md) | Amendment: storage-encryption-at-rest-v2 (per-write CSPRNG nonces) |
| [storage-encryption-at-rest.md](../amendments/storage-encryption-at-rest.md) | Amendment: storage-encryption-at-rest |
| [storage-history-reclaim.md](../amendments/storage-history-reclaim.md) | Amendment: storage-history-reclaim |
| [storage-wal-positions.md](../amendments/storage-wal-positions.md) | storage, exec: what a WAL position means |

### cross-cutting

Count: **9**

| Amendment | Title |
| --- | --- |
| [aiw-256-row-triggers.md](../amendments/aiw-256-row-triggers.md) | AIW-256 · Transactional BEFORE ROW triggers |
| [aiw-73-lateral-hints.md](../amendments/aiw-73-lateral-hints.md) | AIW-73 SQL contract amendment for LATERAL hints |
| [aiw-bit-strings.md](../amendments/aiw-bit-strings.md) | AIW-264 — Shared bit-string representation and codecs |
| [aiw-text-search.md](../amendments/aiw-text-search.md) | AIW-260 · Transactional text-search configuration |
| [p17-errors-positions-type-string.md](../amendments/p17-errors-positions-type-string.md) | Amendment: positions of type-string parse errors |
| [p17-show-settings-command-line.md](../amendments/p17-show-settings-command-line.md) | Server-start settings (`serve -c name=value`) and SHOW show hooks |
| [p18-causes-explain-subquery-scan.md](../amendments/p18-causes-explain-subquery-scan.md) | pgarbor-plan: what EXPLAIN needs to know about a projection |
| [p18-causes-statement-restart.md](../amendments/p18-causes-statement-restart.md) | A statement of a procedure starts again after a catalog change |
| [postgresql-18-7.md](../amendments/postgresql-18-7.md) | The reference is PostgreSQL 18.7 |

### harness

Count: **9**

| Amendment | Title |
| --- | --- |
| [0052-marker-ownership.md](../amendments/0052-marker-ownership.md) | Ownership of unsupported-feature diagnostics |
| [0057-dynamic-marker-inventory.md](../amendments/0057-dynamic-marker-inventory.md) | Inventory of dynamic unsupported-feature descriptions (proposed) |
| [har-01-provider.md](../amendments/har-01-provider.md) | HAR-01 container selection |
| [harness-01-dag-owned-path-globs.md](../amendments/harness-01-dag-owned-path-globs.md) | harness-01: update owned_path_glob of ORACLE-* and SWARM-* seed tasks |
| [harness-02-cli-serve-contract.md](../amendments/harness-02-cli-serve-contract.md) | harness-02: `pgarbor` CLI process contract the harness depends on |
| [harness-03-verifier-integrity.md](../amendments/harness-03-verifier-integrity.md) | Harness verifier integrity |
| [harness-04-embedded-differential.md](../amendments/harness-04-embedded-differential.md) | Socket-free embedded differential transport |
| [harness-05-factory-removal.md](../amendments/harness-05-factory-removal.md) | harness-05: remove the development factory, leases and task DAG |
| [harness-06-volatile-identifiers.md](../amendments/harness-06-volatile-identifiers.md) | harness-06: mask per-run identifiers in message text, and allow a private oracle |

### pgarbor-branches

Count: **9**

| Amendment | Title |
| --- | --- |
| [branch-rename-hook.md](../amendments/branch-rename-hook.md) | Branch rename notification |
| [branches-dx-ports-auth.md](../amendments/branches-dx-ports-auth.md) | Amendment: branches-dx-ports-auth (next-generation §3, B1-B5) |
| [pgarbor-branch-diff.md](../amendments/pgarbor-branch-diff.md) | pgarbor: schema diff of a branch |
| [pgarbor-branches-01-branch-record-v1.md](../amendments/pgarbor-branches-01-branch-record-v1.md) | Amendment request pgarbor-branches-01: BranchRecord v1 fields and byte format |
| [pgarbor-branches-02-storage-reidentify-and-export-publish.md](../amendments/pgarbor-branches-02-storage-reidentify-and-export-publish.md) | Amendment request pgarbor-branches-02: storage re-identify + export publish hook |
| [pgarbor-branches-03-publication-ownership.md](../amendments/pgarbor-branches-03-publication-ownership.md) | Branches 03: guarded export and detach publication |
| [pgarbor-branches-04-fork-point.md](../amendments/pgarbor-branches-04-fork-point.md) | pgarbor-branches amendment 04: retained fork points |
| [pgarbor-branches-05-since-fork.md](../amendments/pgarbor-branches-05-since-fork.md) | pgarbor-branches amendment 05: reset to and compare with the fork point |
| [pgarbor-branches-apply.md](../amendments/pgarbor-branches-apply.md) | pgarbor-branches: apply a branch to its parent |

### pgarbor-common

Count: **4**

| Amendment | Title |
| --- | --- |
| [common-kv-scan-rev.md](../amendments/common-kv-scan-rev.md) | Common, storage, core, exec: reverse KV scan (`KvRead::scan_rev`) |
| [pgarbor-common-01-error-context.md](../amendments/pgarbor-common-01-error-context.md) | pgarbor-common amendment: PgError context fields |
| [pgarbor-common-02-statement-depth.md](../amendments/pgarbor-common-02-statement-depth.md) | common, sql: depth of statements |
| [pgarbor-common-row-versions.md](../amendments/pgarbor-common-row-versions.md) | Common, core, plan, exec, branches: row versions behind `xmin`, `xmax`, `cmin`, `cmax` and `ctid` |

### extensions

Count: **3**

| Amendment | Title |
| --- | --- |
| [ext-bundled-modules.md](../amendments/ext-bundled-modules.md) | More bundled extensions (CAT-EXT-05) |
| [ext-tablefunc.md](../amendments/ext-tablefunc.md) | `tablefunc` (CAT-EXT-05) |
| [ext-triggers.md](../amendments/ext-triggers.md) | Trigger functions of extensions (CAT-EXT-05) |

### pgarbor-wasm

Count: **3**

| Amendment | Title |
| --- | --- |
| [0058-browser-file-images.md](../amendments/0058-browser-file-images.md) | 0058 · Portable in-memory databases |
| [0059-browser-snapshots.md](../amendments/0059-browser-snapshots.md) | 0059 · Named snapshots in the browser |
| [0060-wasm-bound-parameters.md](../amendments/0060-wasm-bound-parameters.md) | 0060 · Bound parameters for WebAssembly |

### pgarbor-api

Count: **1**

| Amendment | Title |
| --- | --- |
| [pgarbor-api-streaming-output-checks.md](../amendments/pgarbor-api-streaming-output-checks.md) | Streaming query output and transaction completion |

### pgarbor-fault

Count: **1**

| Amendment | Title |
| --- | --- |
| [pgarbor-fault-delete-missing-root.md](../amendments/pgarbor-fault-delete-missing-root.md) | pgarbor-fault: `RefModel::delete` on a missing root |

### pgarbor-ffi

Count: **1**

| Amendment | Title |
| --- | --- |
| [clib-native-libraries.md](../amendments/clib-native-libraries.md) | Native libraries for `LANGUAGE C` |

### pgarbor-pgdata

Count: **1**

| Amendment | Title |
| --- | --- |
| [pgarbor-pgdata-01.md](../amendments/pgarbor-pgdata-01.md) | Amendment: `pgarbor-pgdata` leaf crate for static PostgreSQL 18.7 tables |

### pgarbor-repl

Count: **1**

| Amendment | Title |
| --- | --- |
| [pgarbor-repl-01.md](../amendments/pgarbor-repl-01.md) | pgarbor-repl-01: Extract `crates/pgarbor-repl`, deduplicate storage/CRC/reclaim, and wire `pgarbor serve` (#190) |
