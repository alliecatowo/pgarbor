# PGArbor Status

**Current baseline:** `origin/main` @ `b74e9cd63` (Wave 34, PR `#460`, 2026-12-28)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Deep audit:** [`docs/audits/2026-12-wave34-deep-audit.md`](audits/2026-12-wave34-deep-audit.md)

## Verified Parity & Suite Numbers

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | PG 18.7 itself passes 128/130 in the same container setup |
| PG 18.7 `regress` | **234 / 235** (`16` diff lines) | `--features regress-library`; only `misc_functions` (single-file `pg_ls_waldir`/`pg_ls_dir` boundary) |
| `./check` recorded corpus | **5,826 / 5,837** | macOS arm64; 9 oracle-unrecordable, 2 macOS last-digit math diffs, 0 regressions |
| Differential fuzz (3,000 queries) | **0 real wrong rows** | vs pinned PG 18.7 |
| Bundled extensions | **52** | `CREATE EXTENSION bloom` P0 fix tracked in `#462` (Wave 35) |
| Live `SIGKILL` crash torture | **5 / 5 rounds PASS** | `1,292` committed / `0` lost, `521` rolled-back / `0` ghosts, `doctor` rc=0 |
| Drop-in / ORM matrices | **PASS** | Supabase 48/48, ORM+MCP 13/13, multi-ORM 27/27, `sqlx` 16/16, `Dockerfile.postgres-dropin` E2E |

## Wave 34 Shipped (`b74e9cd63`, PR `#460`)

- Closed 8 GitHub issues: `#42`, `#78`, `#151`, `#160`, `#186`, `#210`, `#218`, `#235`.
- Fixed `#160` remaining items (branch history fork-point, gate summary, deferred unique recheck, SQL/JSON pre-pass, multirange binary count, `app-fixtures.sh`, thesaurus ties, partial reads).
- True non-blocking 2-phase `CREATE INDEX CONCURRENTLY` & `REINDEX CONCURRENTLY` (`#186`).
- Zero-dep NEON/AVX2+FMA SIMD `pgvector` distance kernels (2.22× L2 / 2.03× dot arm64 NEON).
- Persistent wire Go SDK & standard `database/sql` driver (79.8× speedup over subprocess).
- Moved dashboard assets into `crates/pgarbor-cli/assets/dashboard/` to unblock `crates.io` `cargo package`.
- CLI DX additions: `pgarbor advisor`, `pgarbor guard`, `pgarbor git-hook`, `pgarbor doctor --fix`.

## Active Wave — Wave 35

Wave 35 burns down the 25 P0 findings and DevEx/lint overhaul filed from the Wave 34 5-auditor deep audit:

- **`#461`**: Storage, Core, Branches, Fault & Replication (12 P0 — ChaCha20 nonce reuse, `reflink_detach`/backup/repl encrypted & deferred commits, split-brain history `Mhist:`/`Mrepl_h:`, 2PC `range_deletes`, lock/group-commit deadlocks, `has_history_reclaim` pin, standby reclaim, repl auth/32-conn cap, SSI scope, CDC drop race).
- **`#462`**: Types, Catalog, SQL & Extensions (3 P0 — `SET TIME ZONE '-1e30'`, `sparsevec_l2_normalize`, `CREATE EXTENSION bloom`).
- **`#463`**: Plan, Exec, Parallelism, Spill, FDW & C11 Host (5 P0 — parallel `Gather` deadlock, C11 host UB & ABI/magic, `LockRows` EPQ bypass, `dblink` cursor SQL injection).
- **`#464`**: Wire Protocol, CLI, MCP, VS Code & Packaging (5 P0 — pre-auth branch routing, MCP protected-branch bypass, replication role/HBA enforcement, `send_signal(u32::MAX)`, VS Code workspace trust).
- **`#465`**: DevEx, `mise.toml`, `.cargo/config.toml`, `lefthook.yml`, dead-script removal & doc consolidation.
- **`#466`**: Deterministic code-health & clippy ratchet gate (`scripts/check_code_health.py`, removing `-A warnings` from CI, fixing `ci-affected.py` blind spots).

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Master plan & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · [`docs/MASTER_PLAN_WAVES_34_40.md`](MASTER_PLAN_WAVES_34_40.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
