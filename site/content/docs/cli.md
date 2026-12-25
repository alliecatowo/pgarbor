+++
title = "CLI"
weight = 20
+++

`pgarbor [--json] [-q] [-v] <command>`. Run `pgarbor <command> --help` for every flag.

| Command | What it does |
|---|---|
| `init FILE` (alias `create`) | Create a database file |
| `exec FILE -c SQL` | Run SQL from `-c`, `-f FILE` or stdin. Use `--command-stdin` to send stdin as a single command like `-c`; `--format table\|csv\|json` |
| `dashboard start` | [Start the local console](@/docs/dashboard.md) with `--dir DIR` and optional `--port PORT` |
| `shell FILE` | Interactive SQL shell |
| `serve FILE` | Serve a branch over the PostgreSQL wire protocol |
| `status`, `inspect`, `doctor` | Summarise, report structure and space, diagnose problems |
| `verify` | Check checksums and structure |
| `compact` | Rewrite the file keeping only reachable pages |
| `dump`, `import` | Write and replay plain SQL |
| `branch ...` | [Branch management](@/docs/branching.md) |
| `version` | Version and build information |

## Which database and branch

The database is the positional `FILE`, else `--db`, else `$PGARBOR_DB`, else the file named by
`--handle` or the nearest `.pgabranch` handle. `-b NAME` picks a branch.

## Serving

`serve` defaults to `127.0.0.1:5432`; `--port 0` picks a free port. `--auth` accepts `auto`, `trust`,
`password`, `md5` and `scram-sha-256`. A non-loopback `--host` needs `--allow-nonloopback` and password
authentication. **There is no TLS**, so keep it on your own machine.

## Dump and import

```sh
pgarbor dump dev.pga -o backup.sql
pgarbor import backup.sql --db restored.pga --create
```

`dump` refuses objects it cannot reproduce. It is not a `pg_dump` replacement.
