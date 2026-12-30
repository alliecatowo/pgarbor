# Amendment: Mixed `ALTER [FOREIGN] TABLE` with foreign `OPTIONS`

Extends the `// CONTRACT` enum `AlterTableCmd` in `crates/pgarbor-sql/src/ir/stmt_ddl.rs` with:

```rust
    /// `apply_foreign_options(table, column, changes)`: standalone `OPTIONS (...)` or
    /// `ALTER [COLUMN] c OPTIONS (...)` sub-command inside a mixed `ALTER [FOREIGN] TABLE`.
    ForeignOptions { column: Option<String>, changes: Vec<pgarbor_catalog::ddl::foreign::OptionChange> },
```

Supporting additions:
- `ForeignStmt::TableMixed { foreign: bool, alter: Box<RawStatement>, slots: Vec<Option<(Option<Ident>, Vec<OptionElem>)>> }` in `crates/pgarbor-sql/src/ext_stmt.rs` to carry mixed `ALTER [FOREIGN] TABLE` statements with exact interleaved action order.
- `CatalogTxn::apply_foreign_options(&mut self, table: Oid, column: Option<&str>, changes: &[OptionChange]) -> Result<Vec<OptionCheck>>` in `crates/pgarbor-catalog/src/ddl/foreign_alter.rs` to apply one foreign `OPTIONS` action within an open `ALTER TABLE` catalog transaction and return the resulting user-defined validator checks.
- The executor collects those checks across all `ForeignOptions` commands in `ddl_table.rs` and invokes `plfunc::validate_options` after `run_ddl` succeeds, rolling back the whole statement if validation fails.
- `rel_locks.rs` takes `LockMode::AccessExclusive` for `AlterTableCmd::ForeignOptions`.
