# PGArbor Status

**Current baseline:** `parity/integration` @ `26c46c1ea` (Wave 93; 39 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 93)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`14` changed lines / `52` unified diff lines) | `misc_functions` only (single-file `pg_ls_waldir`/`pg_ls_dir` boundary) |
| `./check` recorded corpus | **5,826 / 5,837** (`14.69s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,606 run / 12 ignored** | `8,618` total tests (`65.625s`) |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6`, Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9`, WASM `28/28`, VS Code `10/10` live, Swift build OK |

## `pgbench` Performance (Wave 93)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 7,550 | `1.59ms` | **2,515.1** |
| Select-only | `fsync=off, synchronous_commit=off` | 54,682 | `0.146ms` | **27,326.5** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `1.046ms` | **1,912.7** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `0.766ms` | **2,611.0** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.610ms` | **3,280.1** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `11.163ms` | **179.2** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **242** | `19` rustc + `223` clippy; 0 warnings across 18 native crates + `wasm32` |
| `guc_wired` | **333 / 400** (`83.3%`) | 50 non-applicable + 17 optional remaining |
| `large_files` | **7** | Generated/data tables (`pgarbor-pgdata`, `guc_table.rs`) |
| `large_fns` | **0** | Limit: `250` LOC |
| `allow_attrs` | **14** (`14/14` reasoned) | Across `8` distinct lints (`allow_lints=8`) |
| `unsafe_sites` | **214** | Ratcheted |
| `unimplemented_sites` | **240** (`235` prod) | Closed `PULL-TLS` + `OCI-TLS` in Wave 93 (`243 -> 240`) |
| `parser_rs_loc` / `parser_nul_markers` | **549** / **75** | Down from `561` / `89` in Wave 93 (`#236`) |
| `unchecked_abs` | **24** | Across 13 files |
| `contrib_overlap` | **0** | No overlap between contrib and bundled controls |
| `ffi_syms` | **34 / 34** | C ABI surface intact |
| `version_drift` | **0** | Canonical `0.1.0-pre-alpha.5` |

## Open Priority Items (Wave 94+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. `PULL-TLS` and `OCI-TLS` closed in Wave 93 using existing `rustls` (`pgarbor-wire::tls_client`). Active Wave 94 focus areas:

- **S3 HTTPS TLS (`REPL-S3-TLS`):** sole remaining TLS/HTTPS `unimplemented_site`; unify `s3_http.rs` + `oci_store_helpers.rs` onto shared `DeadlineStream` with `pgarbor_wire::tls_client::connect_tls_tcp`
- **Native PG 18 parser (`#236`):** replace remaining `75` `parser_nul_markers` (next batch: `16` in `parser_rewrite_alter.rs`)
- **Hot-file modularization & lint tightening:** split remaining top `>= 730`-LOC files and clear low-hit clippy lints (`ptr_as_ptr`, `checked_conversions`, `needless_raw_string_hashes`, `implicit_clone`)
- **Post-`#186` non-blocking DDL follow-ups:** ongoing operational hardening
- **External physical tools (`#196`):** PG physical WAL / backup interoperability

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
