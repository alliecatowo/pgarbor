# pgarbor-catalog: per-database and cluster-wide role settings

`ExtObject::RoleSetting { oid, role, database, config }` is appended to the persisted `ExtObject`
encoding. It holds the `pg_db_role_setting` rows that neither `Role::config` (one role, all
databases) nor `Database::config` (all roles, one database) can: `(0, 0)` and `(role, database)`.
`CatalogTxn::alter_role_setting` routes `ALTER ROLE {name | ALL} [IN DATABASE d] SET | RESET`.
