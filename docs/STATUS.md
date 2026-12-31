# PGArbor Status

**Current baseline:** `parity/integration` @ `185833ab3` (Wave 94; 40 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 94)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`regress-r2`, `misc_functions` only) | Run 1 hit intermittent `gist` `54000` (`row id space of relation 26752 is exhausted`, tracked in `#481`; solo `2/2` + `regress-r2` `234/235` + 5/5 group-69 stress clean) |
| `./check` recorded corpus | **5,826 / 5,837** (`13.38s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,608 run / 12 ignored** | `8,620` total tests (`74.550s`) |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6`, Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9`, WASM `28/28`, VS Code `10/10` live, Swift build OK |

## `pgbench` Performance (Wave 94)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 6,348 | `1.895ms` | **2,111.2** |
| Select-only | `fsync=off, synchronous_commit=off` | 46,852 | `0.171ms` | **23,395.3** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `1.067ms` | **1,874.5** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `0.805ms` | **2,483.5** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.551ms` | **3,628.1** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `10.183ms` | **196.4** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **246** | `19` rustc + `227` clippy (`+4` locked in Wave 94: `checked_conversions`, `implicit_clone`, `needless_raw_string_hashes`, `ptr_as_ptr`); 0 warnings across 18 native crates + `wasm32` |
| `guc_wired` | **333 / 400** (`83.3%`) | 50 non-applicable + 17 optional remaining |
| `large_files` | **7** | Generated/data tables (`pgarbor-pgdata`, `guc_table.rs`) |
| `large_fns` | **0** | Limit: `250` LOC |
| `allow_attrs` | **14** (`14/14` reasoned) | Across `8` distinct lints (`allow_lints=8`) |
| `unsafe_sites` | **214** | Ratcheted |
| `unimplemented_sites` | **239** (`234` prod) | Closed `REPL-S3-TLS` in Wave 94 (`240 -> 239`); **0 TLS/HTTPS `0A000` sites remain** |
| `parser_rs_loc` / `parser_nul_markers` | **531** / **56** | Down from `549` / `75` in Wave 94 (`#236`) |
| `unchecked_abs` | **24** | Across 13 files |
| `contrib_overlap` | **0** | No overlap between contrib and bundled controls |
| `ffi_syms` | **34 / 34** | C ABI surface intact |
| `version_drift` | **0** | Canonical `0.1.0-pre-alpha.5` |

## Open Priority Items (Wave 95+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. All TLS/HTTPS `0A000` sites (`PULL-TLS`, `OCI-TLS`, `REPL-S3-TLS`) are now closed using existing `rustls =0.23.49`. Active Wave 95 focus areas:

- **Native PG 18 parser (`#236`):** replace next `20` NUL markers (`parser_rewrite_tablesample_conflict.rs`, `parser_rewrite_conflict_expr.rs`, `parser_rewrite_storage.rs`; `56 -> 36`)
- **Intermittent `gist` `54000` (`#481`):** diagnose `row id space of relation <oid> is exhausted` on next repro
- **Targeted `unimplemented_sites` closures:** `currtid.rs:62`, `node_scan_virtual.rs:318`, `eval_call.rs:415`, `serve.rs:379` (`SERVE-SERVER-SETTING`)
- **Hot-file modularization & clippy tightening:** split top `726-734`-LOC files and probe `ref_as_ptr`, `rc_buffer`, `unneeded_field_pattern`, `bool_to_int_with_if`, `naive_bytecount`, `match_wildcard_for_single_variants` (`246 -> 252+`)
- **External physical tools (`#196`) & post-`#186` non-blocking DDL follow-ups**

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
