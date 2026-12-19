Status: ACCEPTED (2026-12-17).
Crate: pgarbor-cli
Affects: pgarbor-cli (serve, control, dump, dump_data)
Leases: CLI-07 (serve), CLI-22 (branch exec), CLI-24 (control), CLI-26 (dump), CLI-27 (dump_data)

# pgarbor-cli-03: serve control publication, dump FK ordering and refusal

## Summary

1. **Control endpoint publication (`CLI-07`, `CLI-24`)**:
   - On Unix, `ControlServer::start` sets `ServeInfo.control = Some(ControlEndpoint { unix_path })`
     immediately after binding and configuring the control socket and atomically rewrites
     `<db>.serve.json` before spawning the accept loop. All subsequent `rewrite_info` calls
     preserve `ServeInfo.control` and the primary listener's `socket_dir`.
   - `serve::run_serve` performs non-fatal discovery/control registration before emitting the
     stdout readiness line (`pgarbor: listening on <host>:<port>` / `ListeningEvent`) so callers
     waiting on readiness observe a live control endpoint immediately without a startup race.
   - `ControlServer::stop` clears `info.control = None` before rewriting `<db>.serve.json` (and is
     idempotent across `Drop`); accepted Unix control streams are explicitly switched back to
     blocking mode (`set_nonblocking(false)`) before reading requests.

2. **Dump constraint ordering, fail-closed refusal, and literal escaping (`CLI-26`, `CLI-27`)**:
   - `dump` separates table constraints into non-FK constraints (`PRIMARY KEY`, `UNIQUE`, `CHECK`)
     and foreign keys (`contype = 'f'`), emitting `CREATE SCHEMA` -> `CREATE TABLE` -> `INSERT`
     data -> non-FK constraints -> secondary indexes -> foreign keys last. Forward-referencing,
     self-referencing, and mutually-referencing foreign keys therefore replay cleanly without
     `42830`.
   - Before publishing any output bytes, `dump` rejects unsupported shapes with exit `8` (`0A000`,
     lease `CLI-26`): table inheritance/partitioning (`pg_inherits`), row-level security policies
     even when RLS is disabled (`pg_policy`), user rules (`pg_rewrite`), user-defined operators,
     casts, collations, conversions, operator classes/families, installed extensions beyond
     `plpgsql`, and non-enforced/unsupported constraints.
   - `dump_data` reads table rows with `SELECT ... FROM ONLY schema.table` as defense-in-depth and
     escapes `\n` and `\r` via `E'...'` literals so emitted `INSERT` statements stay single-line
     and roundtrip losslessly through `ScriptSplitter` and `import`.

Not adopted: the proposed change to `ImportReport.committed` for non-transactional imports. #34 already
fixed the reporting and keeps `committed: false` for any failed import.
