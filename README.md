# PGArbor

[![Tests](https://github.com/alliecatowo/pgarbor/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/alliecatowo/pgarbor/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/alliecatowo/pgarbor?include_prereleases&sort=semver)](https://github.com/alliecatowo/pgarbor/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
![Status: pre-alpha](https://img.shields.io/badge/status-pre--alpha-orange)
![Packages: not yet published](https://img.shields.io/badge/packages-not%20yet%20published-lightgrey)

**PostgreSQL without the server.** PGArbor is a work-in-progress, single-file, branch-native
relational database written in Rust. It aims for behavioral compatibility with PostgreSQL 18, and
it checks that compatibility by running the same tests against a pinned, real PostgreSQL 18.7.

> **Pre-alpha.** The embedded SQL engine, PostgreSQL wire server and CLI are experimental.
> PostgreSQL compatibility is incomplete. Use disposable data and keep the server off untrusted
> networks. Avoid production workloads. Packages are not yet published to crates.io, npm or PyPI.
>
> Branch export and detach without overwrite require a filesystem that supports atomic exclusive
> rename. Linux, Android and macOS use their native operations and fail safely if unsupported.

**Documentation and browser demo:** <https://alliecatowo.github.io/pgarbor/>

**What comes next:** [roadmap](docs/ROADMAP.md) and [PostgreSQL parity tracker](docs/PARITY.md)

![PGArbor CLI creating a single-file database, running SQL, and isolating writes on a branch](docs/media/hero.webp)

## Key features

- **Single `.pga` file storage**: Copy-on-write B+tree with dual superblocks, crash recovery, and deterministic fault-injection testing (torn writes, lost `fsync`, `ENOSPC`).
- **Branch-native workflows**: Create, rename, reset, compare, snapshot, detach, or export copy-on-write branches—plus `.pgabranch` handles for binding workspaces to a branch.
- **Transactional isolation**: MVCC snapshots, savepoints, row locks, deadlock detection, and experimental `SERIALIZABLE` conflict detection.
- **PostgreSQL 18 surface**: Built-in `pg_catalog` and `information_schema`, SQL parser/binder/planner/executor, PostgreSQL wire protocol server (`pgarbor serve`), and interactive/scripted CLI (`pgarbor`).
- **Multi-language & browser bindings**: Embedded Rust crate, C ABI (`libpgarbor_ffi`), Python (`ctypes`), Node (`koffi`), and in-memory WebAssembly (`MemVfs`).
- **Differential oracle verification**: ~5,800 test cases verified against recorded outputs from a pinned PostgreSQL 18.7 container.

## Quickstart

Build the CLI from the workspace and create a single-file database with isolated branches:

```sh
cargo build -p pgarbor-cli

./target/debug/pgarbor init dev.pga
./target/debug/pgarbor exec dev.pga -c "CREATE TABLE notes(id int PRIMARY KEY, body text); INSERT INTO notes VALUES (1,'hello'),(2,'world'); SELECT * FROM notes;"

# Branch from main and insert on the branch without affecting main
./target/debug/pgarbor branch create feature --from main --db dev.pga
./target/debug/pgarbor exec dev.pga -b feature -c "INSERT INTO notes VALUES (3,'draft'); SELECT count(*) FROM notes"
./target/debug/pgarbor exec dev.pga -c "SELECT count(*) FROM notes"
```

You can also open an interactive SQL shell (`./target/debug/pgarbor shell dev.pga`) or start a PostgreSQL wire server (`./target/debug/pgarbor serve dev.pga --port 5432`).

## What exists today

| Layer | Crate | State |
|---|---|---|
| Common types, errors, KV traits | `pgarbor-common` | implemented |
| Single `.pga` file storage: CoW B+tree, dual superblock, crash recovery | `pgarbor-storage` | implemented, unit + property tests |
| Deterministic fault injection (torn writes, lost fsync, ENOSPC) | `pgarbor-fault` | implemented |
| Branches: create/delete/rename/reset, handles, detach/export, reflink | `pgarbor-branches` | implemented |
| Transactions: snapshots, savepoints, row locks, deadlock detection, sequences | `pgarbor-core` | implemented with serializable conflict detection (experimental) |
| Types: numeric, date/time, json/jsonb, arrays, regex, aggregates, … | `pgarbor-types` | implemented |
| Catalog: `pg_catalog`, `information_schema`, DDL, dependencies, ACLs | `pgarbor-catalog` | implemented |
| SQL parser/binder, planner, executor, embedded API | `pgarbor-sql`, `-plan`, `-exec`, `pgarbor` | experimental |
| PG wire protocol server, CLI | `pgarbor-wire`, `pgarbor-cli` | experimental |

## Language bindings and WebAssembly

Everything below was run on this branch (Linux x86_64); the engine is still pre-release, so only the SQL the
engine supports today works.

**C ABI** (`crates/pgarbor-ffi`, header `include/pgarbor.h`). Handles are bound to the creating thread.

```sh
cargo build -p pgarbor-ffi            # target/debug/libpgarbor_ffi.{so,dylib,a}
cargo test -p pgarbor-ffi             # compiles crates/pgarbor-ffi/tests/smoke.c with cc and runs it
```

```c
uint64_t db, s; PgaResult *r;
pga_open("dev.pga", PGA_OPEN_CREATE, &db);
pga_session_open(db, NULL, NULL, NULL, &s);
if (pga_exec(s, "SELECT 1", &r) == 0) { puts(pga_result_value(r, 0, 0, 0)); pga_result_free(r); }
else fprintf(stderr, "%s %s\n", pga_errcode(), pga_errmsg());   // e.g. 23505 duplicate key ...
```

**Python** (`bindings/python`, ctypes, no build step beyond the cdylib; set `PGARBOR_LIB` to override the library path).

```python
import pgarbor
conn = pgarbor.connect("dev.pga")
conn.execute("CREATE TABLE t(id int PRIMARY KEY)")
try: conn.execute("INSERT INTO t VALUES (1),(1)")
except pgarbor.Error as e: print(e.sqlstate)       # 23505
```
Test: `cd bindings/python && uv run --with pytest python -m pytest tests`.

**Node** (`bindings/node`, [koffi](https://koffi.dev) over the C ABI). Test: `cd bindings/node && npm install && npm test`.

```js
const pgarbor = require('./bindings/node');
const c = pgarbor.connect('dev.pga');
console.log(c.exec('SELECT 1 AS one').rows);        // [ [ '1' ] ]
```

**WebAssembly** (`crates/pgarbor-wasm`, in-memory database on `MemVfs`; see [`docs/WASM.md`](docs/WASM.md) for limits).

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.129 --locked
demo/build.sh                                      # builds demo/web/pkg (about 15 MiB wasm, unoptimised)
node demo/test-node.mjs                            # SELECT / CREATE / INSERT / duplicate key under Node
python3 -m http.server -d demo/web 8000            # then open http://localhost:8000
```

## How compatibility is verified

Container commands used by the parity harness and `scripts/cloud-setup.sh` select the same
provider policy: `PGARBOR_CONTAINER_RUNTIME` explicitly selects `docker`, `podman`, or a
PATH-resolvable compatible executable and must have a reachable engine. Without an override,
the harness probes Docker first and then Podman, choosing the first usable engine. Missing
executables and installed but unavailable engines produce distinct errors. The selected provider
is cached for the harness process so startup, readiness, execution, logs, and cleanup stay on
one engine.

`harness/` is a Python verification harness (run with `uv`):

- `tests/cases/` holds about 5,800 differential test cases, authored from the PostgreSQL 18 docs
  and command reference.
- `tests/expected/` holds their reference outputs, recorded **only** from a pinned
  PostgreSQL 18.7 container (`postgres@sha256:ee424c08…`). Expected outputs are never written
  by hand.
- `tests/apps/` holds unmodified client fixture apps (sqlx, node-postgres, Drizzle, Prisma)
  that pass against PostgreSQL 18 and will be pointed at PGArbor.
- Explicitly unsupported operations use SQLSTATE `0A000` with a `pgarbor-unimplemented:` detail.
  Some supported queries still produce results that differ from PostgreSQL. Check the
  differential results for the operations your application uses.
- The embedded SQL tests cover a write-skew example. Two transactions each see two people
  on duty and take a different person off duty. Under REPEATABLE READ both can commit.
  Under SERIALIZABLE one commit fails with SQLSTATE `40001`. Retry the entire transaction
  and recheck the business rule. This test covers one schedule, not full PostgreSQL parity.

```sh
cd harness
uv run python -m pgarbor_harness oracle up      # start the pinned PG18 oracle (Docker preferred)
uv run python -m pgarbor_harness cases validate
uv run pytest -q
cargo test --workspace                          # from the repo root
```

## Design documents

- [`docs/rfcs/PGARBOR_RFC_001.md`](docs/rfcs/PGARBOR_RFC_001.md): vision and architecture
- [`docs/rfcs/PGARBOR_RFC_002_AUTONOMOUS_VERIFICATION.md`](docs/rfcs/PGARBOR_RFC_002_AUTONOMOUS_VERIFICATION.md): verification
- [`docs/upgrading.md`](docs/upgrading.md): which files older builds cannot open, and what to do after an upgrade
- [`contracts/ARCHITECTURE.md`](contracts/ARCHITECTURE.md): frozen architecture contract
- `contracts/crates/*.md`: per-crate contracts

PostgreSQL is a trademark of the PostgreSQL Community Association. PGArbor is not affiliated
with or endorsed by the PostgreSQL project.

## License

Dual-licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
