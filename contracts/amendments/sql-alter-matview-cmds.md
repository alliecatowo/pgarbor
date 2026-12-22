# Amendment: ALTER MATERIALIZED VIEW subcommand list (sql, unit w1b-012)

Status: PROPOSED (implemented with this change; review with the sql owner).

## Change

`crates/pgarbor-sql/src/extra_stmt.rs` gains:

- `ExtraStatement::AlterMaterializedViewCmds { if_exists, name, cmds: Vec<MatViewCmd> }`.
- `MatViewCmd`: `Options(RelOptionAction)`, `Column { column, action: ColumnAttrAction }`, `ClusterOn(Option<Ident>)`.
- `ColumnAttrAction`: `Statistics(i32)`, `Storage(Ident)`, `Compression(Ident)`, `Options(Vec<String>)`, `ResetOptions(Vec<String>)`.

`ExtraStatement::AlterMaterializedView` and `AlterMatViewAction` are unchanged. `RENAME TO`, `RENAME [COLUMN]`,
`SET SCHEMA` and `OWNER TO` still parse to it, as single actions.

## Binding

`binder::ddl_alter_other::bind_alter_matview_cmds` binds the list to one `BoundAlterTable` with keyword
`MaterializedView`. Each command maps to one existing `AlterTableCmd` (`SetOptions`, `ClusterOn`,
`SetColumnAttribute`), so the executor is unchanged. Storage and compression names are checked by the binder
(22023 with the written name). Statistics ranges and the rest of the column attribute checks stay in the catalog.

## Not implemented (0A000, unchanged contract)

`SET ACCESS METHOD`, `SET TABLESPACE`, `[NO] DEPENDS ON EXTENSION` on a materialized view. The parser reports
these as `ExtraStatement::Unsupported` for the whole statement, so none of the list applies.

## Why

The `ALTER MATERIALIZED VIEW ... SET (..)`, `ALTER COLUMN ... SET STATISTICS | STORAGE | COMPRESSION | (..)`
and `CLUSTER ON` forms were all 0A000 before. PG accepts them for materialized views (ATPrepCmd /
ATSimplePermissions for `RELKIND_MATVIEW`).
