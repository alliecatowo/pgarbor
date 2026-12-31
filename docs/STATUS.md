# PGArbor Status

**Current baseline:** `parity/integration` @ `232a7d641` (Milestone Wave 100; 46 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 100)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`16` diff lines) | `misc_functions` only on Run 1; **`5/5` `regress --only gist` PASS** (`#481` fixed & closed!) |
| `./check` recorded corpus | **5,826 / 5,837** (`14.14s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,621 passed / 12 skipped** | `8,633` total tests (`58.241s`), `0` failed (`+3` `#481` tests) |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6` (`smoke.test.js` needs `koffi`), Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9`, WASM `28/28`, VS Code `10/10` live, Swift build OK |

## `pgbench` Performance (Wave 100)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 5,632 | `2.133ms` | **1,875.3** |
| Select-only | `fsync=off, synchronous_commit=off` | 54,934 | `0.145ms` | **27,496.6** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `1.451ms` | **1,378.6** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `1.043ms` | **1,917.3** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.917ms` | **2,180.4** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `10.666ms` | **187.5** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **305** | `19` rustc + `286` clippy; **0 warnings (incl. `unknown_lints`)** native + `wasm32` (`+19` locked in Wave 100) |
| Workspace non-generated file cap | **`<= 700` LOC** | **`NEW_FILE_LOC_LIMIT = 700`** enforced in `check_code_health.py` & baseline; max non-gen file `699` (prod max `679`) |
| `guc_wired` | **333 / 400** (`83.3%`) | 50 non-applicable + 17 optional remaining |
| `large_files` | **7** | Generated/data tables only (`pgarbor-pgdata`, `guc_table.rs`) |
| `large_fns` | **0** | Limit: `250` LOC |
| `allow_attrs` | **14** (`14/14` reasoned) | Across `8` distinct lints (`allow_lints=8`) |
| `unsafe_sites` | **214** | Ratcheted |
| `unimplemented_sites` | **239** (`233` prod) | **0 TLS/HTTPS `0A000` sites remain** |
| `parser_rs_loc` / `parser_nul_markers` | **509** / **0** | `0` `\0pgarbor` sentinels & `0` legacy `\0` fallbacks in `pgarbor-sql` |
| `unchecked_abs` | **24** | All 24 audited: `0` integer overflow risks (19 `f32`/`f64`, 5 `BigDecimal`) |
| `contrib_overlap` | **0** | No overlap between contrib and bundled controls |
| `ffi_syms` | **34 / 34** | C ABI surface intact |
| `version_drift` | **0** | Canonical `0.1.0-pre-alpha.5` |

## Open Priority Items (Wave 101+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. Active Wave 101 focus areas:

- **Unchecked `oid + 1` bounds in bulk `DELETE`:** `crates/pgarbor-exec/src/modify_exec.rs:130,142,146,149` (align with `checked_add(1)`)
- **Clippy deny tightening (`305 -> 320+`):** probe 18 verified real `clippy 0.1.97` lints (`uninit_vec`, `char_indices_as_byte_indices`, `from_raw_with_void_ptr`, `ineffective_open_options`, `readonly_write_lock`, `mut_range_bound`, `zombie_processes`, `suspicious_const_assertions`, `manual_checked_ops`, `manual_saturating_arithmetic`, `manual_unwrap_or_default`, `manual_try_fold`, `manual_slice_size_calculation`, `manual_is_finite`, `redundant_allocation`, `unused_enumerate_index`, `unnecessary_fallible_conversions`, `manual_c_str_literals`)
- **`unsafe_sites` reduction (`214 -> 207`):** replace 3 raw `libc::flock` calls in `doctor.rs`/`doctor_tests.rs` with existing `fs2` dep; consolidate 5 volatile-zeroize loops into `pgarbor-common`
- **External physical tools (`#196`) & post-`#186` non-blocking DDL follow-ups**

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
