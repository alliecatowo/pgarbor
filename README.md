<div align="center">

<a href="https://pgarbor.vercel.app/"><img src="console/public/arbor.png" width="390" alt="An oak and its offshoots on three linked islands"></a>

# PGArbor

**Branch your database like you branch your code.**

One file · Copy-on-write branches · Written in Rust · PostgreSQL 18.7 compatibility in progress

[**Start free**](https://pgarbor.vercel.app/console) · [Try live SQL](https://pgarbor.vercel.app/demo) &nbsp; · &nbsp; [Install](https://pgarbor.vercel.app/install/) &nbsp; · &nbsp; [Quickstart](https://pgarbor.vercel.app/docs/quickstart/) &nbsp; · &nbsp; [Docs](https://pgarbor.vercel.app/docs/) &nbsp; · &nbsp; [Team setup](console/#team-project-pilot) &nbsp; · &nbsp; [Roadmap](docs/ROADMAP.md)

[![Tests](https://github.com/alliecatowo/pgarbor/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/alliecatowo/pgarbor/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/alliecatowo/pgarbor?include_prereleases&sort=semver&color=197346)](https://github.com/alliecatowo/pgarbor/releases)
[![License: PolyForm Small Business](https://img.shields.io/badge/license-PolyForm%20Small%20Business-197346)](#license)
[![Pre-alpha](https://img.shields.io/badge/status-pre--alpha-d89d3d)](docs/PARITY.md)

</div>

PGArbor is an embedded relational database. Put your app's data in a `.pga` file, fork a branch for a migration or a coding agent, then inspect exactly what changed. Branches share unchanged storage pages. You can run the whole workflow offline.

> [!IMPORTANT]
> **Pre-alpha.** Use disposable data. SQL behavior can differ from PostgreSQL. Keep the listener on loopback and [enable TLS](https://pgarbor.vercel.app/docs/cli#require-tls) when testing encrypted connections. Check [release assets](https://github.com/alliecatowo/pgarbor/releases) or build from source.

## Try it in one minute

[Open the browser playground](https://pgarbor.vercel.app/demo), choose **Examples → Raise ticket prices** on `preview`, then press **Run SQL**. Choose **Sales by stage** and run it again. Canopy rises from 72,675 to 81,550 while `main` keeps the original prices. [Compare the rows and save both branches](https://pgarbor.vercel.app/docs/playground/).

For a persistent database, [download the CLI](https://pgarbor.vercel.app/install/), [build it with Cargo](https://pgarbor.vercel.app/install/?package=rust&use=cli) or [embed the Rust engine](https://pgarbor.vercel.app/install/?package=rust). The install page checks your download locally.

To build from a fresh checkout with [mise](https://mise.jdx.dev/) and the pinned Rust toolchain, run the following commands.

```sh
mise install
mise exec -- cargo build --locked -p pgarbor-cli
export PATH="$PWD/target/debug:$PATH"

pgarbor init orchard.pga
pgarbor exec orchard.pga -c "CREATE TABLE trees (id int PRIMARY KEY, stock int); INSERT INTO trees VALUES (1, 8)"
pgarbor branch create preview --from main --db orchard.pga
pgarbor exec orchard.pga -b preview -c "UPDATE trees SET stock = stock + 10"

pgarbor exec orchard.pga -b preview -c "SELECT stock FROM trees"  # 18
pgarbor exec orchard.pga -b main    -c "SELECT stock FROM trees"  # 8
```

Ready to bring the row change back? Run `pgarbor branch apply preview --dry-run --db orchard.pga` to check for conflicts. [Read the rules for applying changes](https://pgarbor.vercel.app/docs/branching/#apply-a-branch-to-its-parent) before removing `--dry-run`. Schema changes need a separate migration.

## Manage files from your browser

[Create a free account](https://pgarbor.vercel.app/console) for one private development project up to 1 MiB. [Save a recovery code](https://pgarbor.vercel.app/docs/platform/#recover-a-forgotten-password) in Account security. Choose **Cloud SQL** for short server-side queries on a saved branch, or **Open database** for browser execution. In Cloud SQL, use **New branch** to isolate a change and **New snapshot** to capture a recovery point. [Save SQL drafts](https://pgarbor.vercel.app/docs/platform/#save-and-reuse-sql) privately across sessions. [Compare branches](https://pgarbor.vercel.app/docs/platform/#compare-two-branches) to see which rows or columns changed without saving your draft. In the browser editor, **Save to cloud** preserves the database and all its branches. Download or restore either of the two previous saves from **Projects → Save history**. Use disposable test data and keep a local copy. [Query a backup without signing in](https://pgarbor.vercel.app/console/recovery) before restoring it. [Verify an encrypted GitHub backup offline](https://pgarbor.vercel.app/docs/platform/#automate-an-offline-backup-check) with branch-specific SQL checks and Prometheus output. [Check the latest scheduled delivery](https://pgarbor.vercel.app/docs/platform/#check-the-latest-github-backup) on your own machine.

[Connect a backend](https://pgarbor.vercel.app/docs/platform/#connect-an-app) with a 24-hour project token or [Vercel workload identity](https://pgarbor.vercel.app/docs/cloud-sdks/#vercel-identity). [Install a Cloud SQL SDK](https://pgarbor.vercel.app/docs/cloud-sdks/) for Node.js, TypeScript, Python, Go or Rust. Changes are discarded by default. Opt into saves with a revision check to protect concurrent edits.

**Give a pull request its own database.** [Connect a staging app](https://pgarbor.vercel.app/docs/platform/#connect-a-preview-app) with a token that expires with its preview. [Create a preview](https://pgarbor.vercel.app/docs/platform/#database-previews), [import SQL from a pinned GitHub commit](https://pgarbor.vercel.app/docs/platform/#import-files-from-github), [test migrations from several repositories together](https://pgarbor.vercel.app/docs/platform/#test-migrations-together), [ask a teammate to review it](https://pgarbor.vercel.app/docs/platform/#review-a-preview) and take the result home as a `.pga` file with a [migration receipt](https://pgarbor.vercel.app/docs/platform/#verify-a-migration-receipt). [Connect up to three repositories](https://pgarbor.vercel.app/docs/platform/#connect-multiple-repositories) to create and retire previews with your PRs.

[Export security history](https://pgarbor.vercel.app/docs/platform/#review-security-history) for recent sign-in and access changes. [Review and pause integrations](https://pgarbor.vercel.app/docs/platform/#pause-integrations-during-an-incident) across a project and its previews. [Monitor a cloud project](https://pgarbor.vercel.app/docs/platform/#connect-monitoring) with Prometheus, Grafana, OpenTelemetry or the [Datadog US1 relay](https://pgarbor.vercel.app/docs/platform/#send-metrics-to-datadog). [Route alerts to Sentry](https://pgarbor.vercel.app/docs/platform/#send-alerts-to-sentry) for missed backups and repeated failures. Track SQL latency, retained database sizes and recovery points without exporting query text. [Review 31 days of usage](https://pgarbor.vercel.app/docs/platform/#track-account-usage), download a CSV or [export daily totals to Databricks](https://pgarbor.vercel.app/docs/platform/#export-usage-to-databricks).

[Open the local editor](https://pgarbor.vercel.app/console?local=1) and choose **Files**. Open a trusted local development file, try a migration on a branch and save a complete `.pga` copy. [Check both branches with the CLI](https://pgarbor.vercel.app/docs/platform/).

Run `pgarbor dashboard start` in a trusted directory of disposable databases. [See the dashboard and setup guide](https://pgarbor.vercel.app/docs/dashboard/) for Node.js requirements, screenshots and branch workflows.

<a href="https://pgarbor.vercel.app/docs/dashboard/"><img src="dashboard/console.png" alt="PGArbor local dashboard with branch navigation and SQL results" width="100%"></a>

## Review a migration across repositories

One API change, one UI change, one database snapshot. In the [private Next.js pilot](console/#team-project-pilot), an organization owner enables projects for a team. The team can then pin both pull requests to a verified file. Reviewers can inspect the proposed SQL on a private copy and take the database offline.

[Run SQL on the private server](console/STACK.md#run-sql-on-the-private-server) · [Walk through a review](https://pgarbor.vercel.app/docs/platform/#review-two-pull-requests-together) · [Set up workplace sign-in](console/#workplace-sign-in-with-openid-connect) · [Connect GitHub Actions](.github/actions/fixture/) · [Monitor the worker](console/#monitor-the-private-pilot) · [Track backup and restore deadlines](console/STACK.md#monitor-backups-and-restore-drills)

[Connect GitHub Actions](https://pgarbor.vercel.app/docs/platform/#connect-github-actions) to test SQL on a disposable cloud copy using short-lived workflow identity.

The playground runs in your browser. Free accounts include 120 Cloud SQL requests per UTC day. [Share a save with a teammate](https://pgarbor.vercel.app/docs/platform/#share-a-save-with-a-teammate) or grant temporary editor access. Managed subscriptions are coming soon.

## From a checkout

[mise](mise.toml) manages the development tools used by the local app and CI. Rust follows [rust-toolchain.toml](rust-toolchain.toml). Run `mise install` once from the root. Docker requires a running container engine.

| Command | What it does |
|---|---|
| `mise run dashboard` | Open the local database console |
| `mise run stack` | Start the [private team workspace](console/STACK.md) with PostgreSQL and a worker |
| `mise run platform` | Run the [Next.js console](console/) on loopback |
| `mise run test` | Test the Rust workspace, Go bindings, MCP and team console |
| `mise run site` | Build the Next.js product site, docs and SQL workspace |
| `mise run native` | Package and verify the CLI, Node and Python bindings |
| `mise run pricing` | Compare the plan catalog with an authenticated Stripe sandbox |

## Pick your workflow

| I want to… | Start here |
|---|---|
| Install a CLI, Python wheel, Node tarball or Docker image | [GitHub package guide](packaging/) |
| Install VS Code, Codex or Claude Code tools | [Downloads and checksums](https://pgarbor.vercel.app/agents/#downloads) · [Setup](packaging/editor-install.md) |
| Give my agent a disposable database | [Codex and Claude Code](plugins/pgarbor/) · [MCP walkthrough](https://pgarbor.vercel.app/docs/agents/) |
| Share a database with a reviewer | [Cloud plans · coming soon](https://pgarbor.vercel.app/pricing/) · [Launch roadmap](docs/COMMERCIAL.md) |
| Use PGArbor from Go | [Go adapter](bindings/go/) |
| Embed SQL in an application | [Rust, Python, Node and C](#language-bindings-and-webassembly) |
| Connect a local PostgreSQL client | [Serve a branch](https://pgarbor.vercel.app/docs/cli/#serving) |
| Give each worktree its own data | [Branch handles](https://pgarbor.vercel.app/docs/branching/#handles) |
| Move a branch to a standalone file | [Export and detach](https://pgarbor.vercel.app/docs/branching/#export-or-detach) |
| See what still differs from PostgreSQL | [Parity tracker](docs/PARITY.md) |
| Help build PGArbor | [Contributing](CONTRIBUTING.md) · [Design documents](#design-documents) · [Hosted service proposal](docs/HOSTED.md) |

Branch export and detach without overwrite require a filesystem with atomic exclusive rename. Linux, Android and macOS use their native operations and fail safely if unsupported.

<details>
<summary>Watch the CLI create a file and isolate a write</summary>

![CLI branch walkthrough](docs/media/hero.webp)

</details>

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

Use the bindings from this checkout. Each example assumes a fresh database.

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
mise install
mise run wasm                                      # builds demo/web/pkg and runs the Node smoke test
python3 -m http.server -d demo/web 8000            # then open http://localhost:8000
```

## How compatibility is verified

[Explore 5,837 recorded cases](https://pgarbor.vercel.app/compatibility). The December 25 runs passed **5,827 on Linux** and **5,826 on macOS arm64**. Nine cases were quarantined. The other differences involve floating-point math. The [parity tracker](docs/PARITY.md) lists revisions and PostgreSQL’s own regression and isolation results.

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

New first-party work is source-available under [PolyForm Small Business 1.0.0](LICENSE). Review [eligibility and earlier MIT and Apache grants](LICENSING.md) before use.
