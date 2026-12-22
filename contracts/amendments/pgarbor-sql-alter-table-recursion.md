# ALTER TABLE recursion

Replaces the "0A000 (EXE-33) until recursion exists" rule of `pgarbor-sql-06-table-hierarchies.md`.

- `AlterTableCmd::AlterColumnType` gains `inheritor_defaults`: the own default of each inheritor,
  converted to the new type by the binder. `new_default` is the named table's default only.
- The executor translates `using` to each inheritor's column layout before the row rewrite.
- `CatalogTxn::alter_*` (`ddl/recurse.rs`) are the recursing forms of the single-table catalog calls:
  generation expressions, identity (partitions only, sharing the parent's sequence), column
  statistics and storage, renames, and `ONLY` primary keys (invalid index on the partitioned table).
- A partition's identity column has no dependency edge from the shared sequence: the partitioned
  table alone owns it.
