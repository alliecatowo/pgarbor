# `pgarbor-pg-host` (RFC 003 Milestone 2)

Minimal pure-C11 POSIX out-of-process worker for loading compiled PostgreSQL 18.7-ABI
extensions over a Unix domain socket using bounded `[u32 LE len][JSON]` frames.

`CREATE FUNCTION ... LANGUAGE c` remains disabled (`0A000`) by default in SQL; the host
is only launched explicitly via `pgarbor_exec::ext_host::HostClient::spawn`.

## Files

- `pg18_abi.h` — minimal PG 18.7-compatible ABI header (`Pg_magic_struct` = 56 bytes,
  `PG_MODULE_MAGIC`, `PG_FUNCTION_INFO_V1`, `FunctionCallInfo`, `PG_GETARG_*`,
  `PG_RETURN_*`, exported hook globals, `RegisterBackgroundWorker`,
  `RequestAddinShmemSpace`, `pgarbor_spi_execute`).
- `pgarbor_pg_host.c` — zero-dependency C11 POSIX host binary (`--socket <unix_path>`).
- `Makefile` — builds `pgarbor-pg-host` and the three test extensions into `BUILD_DIR`
  on both macOS (`.dylib`) and Linux (`.so`).
- `test_ext/sample_ext.c` — valid PG 18.7 extension exporting `add_ints`, `echo_upper`,
  and `spi_eval` (re-entrant `pgarbor_spi_execute`).
- `test_ext/bad_magic_ext.c` — PG 17 (`170000`) magic block for version-mismatch rejection.
- `test_ext/hook_ext.c` — sets `planner_hook` in `_PG_init` for fail-closed `0A000` rejection.

## Build

```sh
make -C tools/pgarbor-pg-host BUILD_DIR=/tmp/pgarbor-pg-host-build
```

## ABI conventions

- `FunctionCallInfoBaseData.pgarbor_ret_kind` carries an explicit `PgArborRetKind` tag set
  by `PG_RETURN_INT32`, `PG_RETURN_INT64`, `PG_RETURN_CSTRING`, and `PG_RETURN_NULL` so
  values serialize unambiguously without type-guessing or undefined behavior.
- `NullableDatum.raw_text` carries the JSON text representation alongside `Datum value`
  so `PG_GETARG_INT32`, `PG_GETARG_INT64`, and `PG_GETARG_CSTRING` work safely over the
  text-based JSON call protocol.
- `PG_RETURN_CSTRING` pointers are borrowed by the host for reply serialization and are
  not freed by the host.
- `pgarbor_spi_execute` returns `malloc`'d strings in `*out_val` / `*out_err`; callers
  must `free()` them.
