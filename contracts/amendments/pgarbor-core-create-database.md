# pgarbor-core / branches / catalog / exec: CREATE DATABASE and DROP DATABASE

Extends core amendments 02 and 05.

- `Txn::create_database(oid, DatabaseSource)` and `Txn::drop_database(oid, name, force)` record tree
  operations that `apply_commit` applies in the same storage commit as the `pg_database` row.
  `Copy` shares the template's tree (after storing its sequence state); `Fresh` writes new entries.
- `ops::add_database` / `ops::remove_database` edit `BranchRecord.extra_databases`.
- `ExecTxn` gains `create_database` / `drop_database`.
- `CatalogTxn::create_database` / `drop_database`; `BoundCreateDatabase` carries PG's options.
- Sessions may connect to created databases. The compiled-in templates have no tree.

Not implemented: template0 with another encoding or locale, ICU and builtin locale providers,
DROP DATABASE of the primary (`postgres`) tree.
