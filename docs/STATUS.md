# PGArbor Status

**Current baseline:** `parity/integration` @ `edcc0e29b` (Wave 92; 38 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 92)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`16` diff lines) | `misc_functions` only (single-file `pg_ls_waldir`/`pg_ls_dir` boundary) |
| `./check` recorded corpus | **5,826 / 5,837** (`14.49s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs; 0 regressions |
| Bundled extensions | **52 / 52** | All bundled extension suites passing |
| Drop-in / compatibility matrix | **49 / 49** | End-to-end drop-in checks passing |
| Rust workspace (`nextest`) | **8,600 run / 12 ignored** | `8,612` total tests |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6`, Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9`, WASM `28/28`, VS Code `10/10`, Swift build OK |

## `pgbench` Performance (Wave 92)

> **Durability disclosure:** PGArbor non-durable numbers use `fsync=off, synchronous_commit=off` (comparable to an `fsync=off, synchronous_commit=off` PostgreSQL 18.7 configuration). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | TPS |
|---|---|---|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | **2,435.4** |
| Select-only | `fsync=off, synchronous_commit=off` | **26,680.0** |
| `-M simple` | `fsync=off, synchronous_commit=off` | **1,652.6** |
| `-M extended` | `fsync=off, synchronous_commit=off` | **2,290.8** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | **3,124.1** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | **194.5** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **242** | `19` rustc + `223` clippy; 0 warnings across 18 native crates + `wasm32` |
| `guc_wired` | **333 / 400** (`83.3%`) | 50 non-applicable + 17 optional remaining |
| `large_files` | **7** | Generated/data tables (`pgarbor-pgdata`, `guc_table.rs`) |
| `large_fns` | **0** | Limit: `250` LOC |
| `allow_attrs` | **14** (`14/14` reasoned) | Across `8` distinct lints (`allow_lints=8`) |
| `unsafe_sites` | **214** | Ratcheted |
| `unimplemented_sites` | **243** (`238` prod) | Fail-closed `0A000` |
| `parser_rs_loc` / `parser_nul_markers` | **561** / **89** | Native parser cleanup tracked under `#236` |
| `unchecked_abs` | **24** | Across 12 files |
| `contrib_overlap` | **0** | No overlap between contrib and bundled controls |
| `ffi_syms` | **34 / 34** | C ABI surface intact |
| `version_drift` | **0** | Canonical `0.1.0-pre-alpha.5` |

## Open Priority Items (Wave 93+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. Active Wave 93 focus areas:

- **TLS for pull/OCI:** `PULL-TLS` / `OCI-TLS`
- **`unimplemented_sites` closures:** genuine `0A000` burn-down (keeping format/protocol boundaries fail-closed)
- **Hot-file modularization:** split remaining files `>= 700` LOC across engine crates
- **Native PG 18 parser (`#236`):** reduce `parser_nul_markers` (`89`)
- **Non-blocking DDL (`#186`):** `CREATE INDEX CONCURRENTLY` follow-ups
- **External physical tools (`#196`):** PG physical WAL / backup interoperability

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
