# pgarbor-cli: psql command-line flags for `pgarbor shell`

Status: implemented by lane s2-psql-flags.

## What changes in the frozen argv

`pgarbor shell` accepts the psql 18 flags that do not clash with PGArbor's own:

- `-c` and `-f` repeat and run in the order given (`ShellArgs::sources`, read from the parser's
  indices). `-f -` reads standard input. `-c` with `-f` together is no longer an error.
- `-1`, `--set NAME=VALUE` (psql `-v`), `-X`, `-A`, `--csv`, `-t`, `-x`, `-F`, `-R`, `-z`, `-0`,
  `-P VAR[=ARG]`, `-H` (refused with 0A000), `-T`, `-e`, `-E`, `-a`, `--echo-errors`, `-s`, `-S`,
  `-o`, `-L`, `-n`, `-l`, and the long names `--file` (alias `--script`), `-U` and `-d` for
  `--user` and `--database`.

Clashes with PGArbor's own flags, which keep PGArbor's meaning:

- `-v`: the global `--verbose`. psql's variable flag is `--set` (alias `--variable`) only.
- `-b`: `--branch`. psql's echo-errors flag is `--echo-errors` only.
- `-q`: the global `--quiet`, which already means "no informational output". It reaches the
  shell as `ctx.quiet`.
- `-h`, `-p`, `-w`, `-W`: host, port and password, which a file database does not have.

## ShellSettings (CONTRACT type)

Five fields are added: `quiet`, `echo_queries`, `echo_all`, `echo_errors`, `single_step`. They
hold the psql run-mode flags. Their defaults are the old behaviour.

## Exit status

As psql's main: the status is that of the last `-c` or `-f` action. A failed `-c` is 1. A failed
`-f` is 0, or 3 with `ON_ERROR_STOP`. `-1` ends with COMMIT, or ROLLBACK when `ON_ERROR_STOP` stopped
the run on a failure.

## Lease

`-H` returns `PgError::unimplemented("CLI-29", ...)`.

## Startup file and environment

`~/.psqlrc` (or `$PSQLRC`) runs before the first action of a `-c`, `-f` or piped run, unless `-X`.
`PSQL_PAGER` is read after `PGARBOR_PAGER` and before `PAGER`. `\setenv` and `\getenv` use
`ShellSettings::env`, an overlay on the process environment.

## Meta commands and copy

`\qecho`, `\warn`, `\setenv` and `\getenv` are added to the meta table. `\echo` joins its words as psql
does (`-n` as the first word drops the newline). `\copy TABLE FROM stdin` reads the lines after it up to
`\.` (the splitter treats it as `COPY ... FROM STDIN`). `\copy ... FROM stdin` in an interactive line
still refuses with CLI-09.

## exec

`pgarbor exec -c` sends the whole string as one query, as psql does, so its statements share one
transaction. `--continue-on-error` keeps the per-statement split. A DML statement with RETURNING now prints its
command tag after the rows, as psql does.
