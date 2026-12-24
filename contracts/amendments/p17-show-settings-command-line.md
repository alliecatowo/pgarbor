# Server-start settings (`serve -c name=value`) and SHOW show hooks

`pgarbor serve` accepts `-c name=value` (repeatable, long form `--set`), as PostgreSQL's `postgres -c`.
Each value is validated against the GUC table when the command starts, and it is reported with
source `command line` in SHOW and `pg_settings`. `RESET` returns to it.

* `ServeOpts::settings` is the new option (CONTRACT `ServeOpts`).
* `GucSource::CommandLine` (`command line`) is the new source (CONTRACT `GucSource`). It is the
  reset source of a value applied by `GucTable::apply_command_line`, which accepts any context.
* `ServerConfig::command_line_gucs` and `SessionOptions::command_line_gucs` carry the values to every
  session. They are applied before the client's startup parameters, so a client still overrides them.
* Only session settings (`User` and `Superuser` context) and `max_connections`, `max_prepared_transactions` and
  `listen_addresses` are accepted. Any other server setting (for example `fsync`, `autovacuum`) returns `0A000`
  (`SERVE-SERVER-SETTING`), because PGArbor does not apply it and must not report it as set.
* `max_connections` sets the session limit and `max_prepared_transactions` the two-phase commit limit; each
  overrides its dedicated `serve` option. `listen_addresses` sets the one bind host; a list or `*`
  returns `0A000` (`SERVE-LISTEN-LIST`).

Show hooks (PostgreSQL `show_hook`, `guc_value::show_hook`): `data_directory_mode`, `log_file_mode` and
`unix_socket_permissions` show as zero-padded octal (`0700`) in SHOW, `pg_settings.setting` and `SHOW ALL`.
`archive_command` shows `(disabled)` unless `archive_mode` is `on` or `always`.
A real GUC with a unit (`autovacuum_vacuum_cost_delay`) shows its boot value in that unit (`2ms`), and
`pg_settings.setting` gives the number in that unit.
