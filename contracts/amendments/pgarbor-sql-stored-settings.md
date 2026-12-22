# pgarbor-sql: settings stored for a role or a database

`ALTER ROLE ... [IN DATABASE d] SET | RESET` and `ALTER DATABASE ... SET | RESET` use the grammar of a routine's `SET`
clause (`RoutineSetting`), so `ROLE`, `SESSION AUTHORIZATION`, `SCHEMA`, `NAMES`, `TIME ZONE` and `XML OPTION` work in
all three.

- `AlterAction::RoleConfig { role, database, change: ConfigChange }` replaces the separate name, value and
  from-current fields. `AlterAction::DatabaseConfig { name, change }` replaces `DatabaseConfig`,
  `DatabaseConfigFromCurrent` and `DatabaseResetAll`.
- The executor checks who may store the setting before it checks the setting, and stores the canonical parameter name.
- `GucAccess::connection_value(name)` is the value RESET returns to. For `session_authorization` it names the user who
  connected.
- At login the stored settings apply in the order: every role, the database, the role, the role in the database.
  A `role` setting becomes the current role and the value of `RESET ROLE`.
