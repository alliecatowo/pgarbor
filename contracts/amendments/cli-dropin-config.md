# Amendment: cli-dropin-config (drop-in `postgres` / `initdb`, config files, `ALTER SYSTEM`, `pg_hba.conf`)

Status: implemented (unit `4G-drop-in-server-config`, `docs/design/next-generation.md` §4 A2 & A3).
Touches: `pgarbor` (`guc_system.rs`), `pgarbor-wire` (`config.rs`, `auth.rs`), `pgarbor-cli` (`config_file.rs`, `hba.rs`, `cmd/initdb.rs`, `cmd/postgres_front.rs`, `lib.rs`).

## 1. Configuration files and precedence

`postgresql.conf` and `postgresql.auto.conf` are parsed with PostgreSQL 18 syntax (`name = value` or `name value`, `#` comments, single-quoted strings with `''` and backslash/octal escapes, `include`, `include_if_exists`, `include_dir` sorted in ASCII byte order, nesting depth limit 10). Parse errors return `SqlState::CONFIG_FILE_ERROR` (`F0000`) with file name and line number.

Effective precedence (lowest to highest):
1. `postgresql.conf` and included files (in file order).
2. `postgresql.auto.conf` (written atomically by `ALTER SYSTEM` with temp file + `fsync` + rename + directory `fsync`).
3. Command-line `-c name=value` flags.

## 2. `ALTER SYSTEM` and live reload (`SIGHUP` / `pg_reload_conf()`)

* `guc_system.rs` validates parameter names against PostgreSQL's `GUC_DISALLOW_IN_FILE` / `GUC_DISALLOW_IN_AUTO_FILE` list and rejects `GucContext::Internal` parameters with `55P02`.
* Changes to `GucContext::Postmaster` parameters are written to `postgresql.auto.conf` and reported in `ReloadReport::pending_restart` on reload rather than mutated live.
* Reloading validates the merged configuration before committing; a syntax or range error leaves the previous valid configuration in force.
* `reload_database_config` syncs `postgresql.auto.conf` (when present) into the container's `auto_conf`, reloads `ServerSettings`, notifies autovacuum, and updates `pg_conf_load_time()`.

## 3. `pg_hba.conf` enforcement

* `pgarbor_wire::config` adds `HbaConfig`, `HbaRule`, `HbaConnType`, `HbaAuthMethod`, `HbaDbPattern`, `HbaUserPattern`, and `HbaAddrPattern`.
* `ServerConfig::hba` is `Option<Arc<RwLock<HbaConfig>>>` (default `None`, preserving existing `AuthPolicy` behavior). `ServerConfig::with_hba` attaches a rule set; `ServerConfig::reload_hba` swaps it atomically for live `SIGHUP` reloads.
* Matching runs in rule order (first match wins) for `local`, `host`, `hostssl`, `hostnossl`, `hostgssenc`, `hostnogssenc`; database selectors (`all`, `sameuser`, `samerole`, `replication`, exact, `@file`); user selectors (`all`, exact, `+group`, `@file`); and addresses (`all`, `samehost`, `samenet`, CIDR, IP + contiguous netmask, hostname).
* Supported methods: `trust`, `reject`, `password`, `md5` (upgrades to SCRAM when the stored verifier is SCRAM), `scram-sha-256`. Recognized unsupported methods (`peer`, `ident`, `ldap`, `gss`, `sspi`, `pam`, `bsd`, `radius`, `cert`, `oauth`) return `PgError::unimplemented("HBA-METHOD", ...)` (`0A000`) when matched.
* `+group` without a membership resolver returns `0A000` (`HBA-GROUP`); unexpanded `@file` references return `0A000` (`HBA-FILE-REF`).
* Missing match or `reject` returns FATAL `28000` with PostgreSQL-compatible wording.
* `pgarbor_cli::hba` expands `include*` directives and `@file` lists, and provides `parse_hba_collect_errors` mirroring `pg_hba_file_rules`.

## 4. Drop-in `postgres` and `initdb` front-ends

* `initdb` supports `-D`/`--pgdata`, `-U`/`--username`, `--pwfile`, `-A`/`--auth`, `--auth-host`, `--auth-local`, `-E`/`--encoding`, `--locale`, `-N`/`--no-sync`, `-k`/`--data-checksums`, `--help`, `--version`.
* `postgres` supports `-D`, `-c name=value`, `-h`, `-p`, `-k`, `-N`, `-B`, `-C <param>`, `--config-file`, `--hba-file`, `--help`, `--version`, plus `PGDATA`, `PGPORT`, `POSTGRES_USER`/`_FILE`, `POSTGRES_PASSWORD`/`_FILE`, `POSTGRES_DB`/`_FILE`, `POSTGRES_HOST_AUTH_METHOD`, and `POSTGRES_INITDB_ARGS` (quote-aware split, no shell).
* `VAR` and `VAR_FILE` are mutually exclusive (exit 64 when both are set); trailing `\r\n`/`\n` is stripped from `*_FILE`.
* First start runs `/docker-entrypoint-initdb.d/*` in lexicographical order: `*.sql` via the embedded API, executable `*.sh` via `/bin/sh` with `PG*` env vars; non-executable `*.sh` are logged and skipped; compressed `*.sql.{gz,xz,zst}` return `0A000` (`INITDB-COMPRESSED`).
* Signals in `postgres_front`: `SIGHUP` reloads configuration and `pg_hba.conf` live; `SIGTERM` / `SIGINT` shut down cleanly and exit 0.
* Startup emits `LOG:  database system is ready to accept connections` to stderr after listeners are bound.
* Exit codes: `0` clean shutdown / help / version / `-C`, `1` startup/script failure, `2` address in use, `6` already exists, `7` refused (real PostgreSQL cluster / unsafe bind), `64` usage error.

## 5. Safety invariants

* Any directory containing both `PG_VERSION` (file) and `base/` (directory) is refused with exit `7` (`Exit::REFUSED`) and is never modified.
* PGArbor writes `PGARBOR_VERSION` instead of `PG_VERSION`.
* First start builds into `pgarbor.pga.init` and atomically renames to `pgarbor.pga` only after bootstrap and config generation succeed.
* On Linux, known network filesystems detected via `/proc/mounts` emit a warning.

## 6. Pending wiring registrations

* `crates/pgarbor/src/lib.rs`: `pub mod guc_system;`
* `crates/pgarbor-cli/src/cmd/mod.rs`: `pub mod initdb;` and `pub mod postgres_front;`
* `crates/pgarbor/tests/it/main.rs`: `mod wave4_dropin_config;`
