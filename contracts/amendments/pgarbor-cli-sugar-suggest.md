# pgarbor-cli: did-you-mean and caret extras (issue 146)

Status: amendment to the `pgarbor` CLI (`crates/pgarbor-cli`). Extends the CONTRACT-marked `Cli` help
text only; no command, flag, exit code or SQLSTATE changes.

1. Terminal-only extras. Output that the tool shares with psql, pg_dump or pg_restore stays byte for byte
   PostgreSQL's when stderr is not a terminal. The extras print only when stderr is a terminal
   (`suggest::stderr_extras`), and never when `PGARBOR_EXTRAS=0` is set (documented in `pgarbor --help`).
2. What the extras add:
   - a missing relation (42P01 `relation "x" does not exist`) or an unknown setting (42704
     `unrecognized configuration parameter "x"`) with no server HINT gets `HINT:  did you mean "y"?`, read
     from the session's catalog with one query (`render::did_you_mean`). Not inside a failed transaction.
   - a mistyped backslash command in `shell` gets `did you mean \y?` before `Try \? for help.`.
   - a missing database file gets the nearest `*.pga` file of its directory in the hint.
   - shell, exec and serve give an unknown branch the same "did you mean" hint as the branch commands.
   - the caret under an error position follows tab stops and wide characters.
3. Unchanged: clap's own "tip: a similar subcommand/argument exists" lines, and the branch and snapshot hints
   of `branch` commands (`contracts/amendments/pgarbor-cli-branch-errors.md`), which are not terminal-only.
