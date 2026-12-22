# Amendment: ALTER DATABASE actions (w1b-045)

Status: applied with the change that introduces it.

`AlterDatabaseAction` (crates/pgarbor-sql/src/extra_stmt.rs) gains two variants:

- `ResetAll`: `ALTER DATABASE d RESET ALL`. Previously parsed as `Set { name: "all", reset: true }`,
  which removed only a setting named `all`. Now removes every database-level setting.
- `SetTablespace(Ident)`: `ALTER DATABASE d SET TABLESPACE t`. Previously parsed as unsupported at
  parse time, which hid the PG syntax errors (42601) and the transaction-block check (25001).

`AlterAction` (crates/pgarbor-sql/src/ir/stmt.rs) gains `DatabaseConfigFromCurrent { name, guc }`
(`SET guc FROM CURRENT`, value read from the session), `DatabaseResetAll { name }` and
`DatabaseTablespace { name, tablespace }`. The tablespace action is bound without the database lookup so
that the transaction-block check (25001) runs before the lookup (3D000); the executor then looks the
database up and reports the move itself as unsupported.

The bare form `ALTER DATABASE d` (empty option list) is accepted as a no-op command.
