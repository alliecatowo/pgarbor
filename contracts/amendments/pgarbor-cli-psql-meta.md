# pgarbor-cli: psql backslash commands in the shell (CLI-09)

Status: proposed with the p17-sugar-psql unit (issue 146).

## Problem

`\i`, `\o`, `\set`, `\c`, `\copy`, `\sf`, `\sv`, `\h`, `\if` and the catalog listings were
missing or refused. `\i` was refused with 0A000 although the shell can run scripts.

## Change

Backslash commands in `cmd/shell_meta.rs` and the new `cmd/shell_describe.rs`:

- `ShellSettings` gains `variables` (`\set`), `current_script` (for `\ir`), `include_depth`
  (nesting limit 64) and `conditionals` (`\if` blocks). `Default` still gives the old behavior,
  so scripts without these commands run as before.
- `Ctx` gains `saved_out`: while `\o FILE` is active, `out` is the file and `saved_out` the
  terminal. Piped output without `\o` is unchanged.
- `cmd/shell.rs`: `run_script` takes the script path (for `\ir`); `process_items` is
  `pub(crate)` so `\i` can run an included file with the same loop; statements are
  interpolated with `:name` only when a variable exists or is referenced; items inside a
  false `\if` branch are skipped.
- `copy_io.rs`: `\copy` runs COPY through the client (file to `FROM STDIN`, `TO STDOUT` to a
  file or the terminal). `FROM stdin` is refused with 0A000.
- `\d`, `\dt`, `\l` and the other listings: a `+` modifier other than `\du` and `\dg` is refused
  with 0A000 instead of being ignored. `\d` of an index or sequence is refused the same way.

Listings `\du \dg \dx \dT \dD \dm \dE \df` and definitions `\sf \sv` print the layouts of psql
18. `\d NAME` shows columns, indexes, check and foreign-key constraints, referencing keys,
triggers and view definitions. `\h` gives short syntax for common SQL commands.

Not done: `\dp`, `\gset`, `\gexec`, `\g`, `\gx`, `\prompt`, `\password`, `\d+` columns, `\dt S`.
