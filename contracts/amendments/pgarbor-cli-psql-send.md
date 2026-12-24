# pgarbor-cli: psql send commands (`\g`, `\gx`, `\gset`, `\gexec`)

Changes `sql_script::ItemKind` and `cmd/shell` (both CONTRACT).

- `ItemKind::Sent { command }` is a statement that a send command ends. `text` is the SQL before the
  command (no `;`; empty when nothing is pending, which re-sends the previous query as psql does);
  `command` is the backslash command with its argument, without the newline.
- The splitter ends a statement at a `\g`-family word (`g`, `gx`, `gset`, `gexec`, `gdesc`,
  `crosstabview`) outside quotes and comments, and also when such a command starts a line between
  statements.
- `shell` runs `\g`, `\g FILE`, `\g |COMMAND`, `\gx`, `\gset [PREFIX]` and `\gexec` (`shell_send.rs`).
  `\gdesc` prepares the statement without running it and lists its columns with a query, as psql does.
  `\g (options)` and `\crosstabview` return unimplemented (CLI-09).
- `exec` and `import` accept a plain `\g` (the same as `;`) and refuse the other send commands
  with unimplemented (CLI-09), since they have no result sinks.
- `ShellSettings.previous_query` holds the last query sent, for an empty send command.
- `\;` inside a line is psql's own statement separator: the statement before it runs as its own
  item, and the backslash is not part of the SQL.
- After each query the user enters, `shell` sets ERROR, SQLSTATE, ROW_COUNT and, on an error,
  LAST_ERROR_SQLSTATE and LAST_ERROR_MESSAGE (`shell::set_result_variables`). `\set NAME 'value'`
  takes the value without its quotes.
