# PGArbor Status

**Current baseline:** `parity/integration` @ `e5c0ba53d` (Wave 101; 47 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 101)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`16` diff lines) | `misc_functions` only on Run 1 |
| `./check` recorded corpus | **5,826 / 5,837** (`13.0s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,624 passed / 12 skipped** | `8,636` total tests (`59.317s`), `0` failed (`+3`: `zeroize_*`, `memtxn` `54000`) |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6` (`smoke.test.js` needs `koffi`), Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9`, WASM `28/28`, VS Code `10/10` live, Swift build OK |

## `pgbench` Performance (Wave 101)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 6,354 | `1.893ms` | **2,112.8** |
| Select-only | `fsync=off, synchronous_commit=off` | 60,769 | `0.132ms` | **30,312.9** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `1.151ms` | **1,737.9** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `0.842ms` | **2,375.1** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.695ms` | **2,878.0** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `10.437ms` | **191.6** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **324** | `19` rustc + `305` clippy; **0 warnings (incl. `unknown_lints`)** native + `wasm32` (`+19` locked in Wave 101) |
| Workspace non-generated file cap | **`<= 700` LOC** | `NEW_FILE_LOC_LIMIT = 700`; max non-`main.rs` non-gen file **`676`** (`tests/it/main.rs` `694`) |
| `guc_wired` | **333 / 400** (`83.3%`) | 50 non-applicable + 17 optional remaining |
| `large_files` | **7** | Generated/data tables only (`pgarbor-pgdata`, `guc_table.rs`) |
| `large_fns` | **0** | Limit: `250` LOC |
| `allow_attrs` | **14** (`14/14` reasoned) | Across `8` distinct lints (`allow_lints=8`) |
| `unsafe_sites` | **207** | Ratcheted down **`214 -> 207`** (`-7`: shared `pgarbor_common::secret` zeroize + safe `File::try_lock()`) |
| `unimplemented_sites` | **239** (`233` prod) | **0 TLS/HTTPS `0A000` sites remain** |
| `parser_rs_loc` / `parser_nul_markers` | **509** / **0** | `0` `\0pgarbor` sentinels & `0` legacy `\0` fallbacks in `pgarbor-sql` |
| `unchecked_abs` | **24** | All 24 audited: `0` integer overflow risks (19 `f32`/`f64`, 5 `BigDecimal`) |
| `contrib_overlap` | **0** | No overlap between contrib and bundled controls |
| `ffi_syms` | **34 / 34** | C ABI surface intact |
| `version_drift` | **0** | Canonical `0.1.0-pre-alpha.5` |

## Open Priority Items (Wave 102+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. Active Wave 102 focus areas:

- **Clippy deny tightening (`324 -> 340+`):** probe 20 verified real `clippy 0.1.97` lints (`cast_slice_different_sizes`, `cast_slice_from_raw_parts`, `cast_nan_to_int`, `cast_enum_truncation`, `derived_hash_with_manual_eq`, `derive_ord_xor_partial_ord`, `eager_transmute`, `transmute_int_to_non_zero`, `transmuting_null`, `unused_io_amount`, `reversed_empty_ranges`, `size_of_in_element_count`, `serde_api_misuse`, `suspicious_open_options`, `implicit_saturating_add`, `implicit_saturating_sub`, `multiple_unsafe_ops_per_block`, `precedence_bits`, `manual_let_else`, `significant_drop_tightening`)
- **Unchecked `.len() as u32` truncations:** audit/harden binary encoding & vector/index paths (`wal/v1.rs`, `gist_tree.rs`, `spgist_*.rs`, `vector_index_*.rs`, `dml_insert_encode.rs`, `plpgsql/hook*.rs`)
- **Remaining `670–676` LOC hot files:** `parser_extra.rs`, `session_fns.rs`, `object_store.rs`, `array/funcs_ops.rs`, `array/funcs.rs`, `binder/literal.rs`, `shell_describe.rs`, `window.rs`, `txn.rs`, `vector_metrics.rs`, `wal/v1.rs`, `info.rs`, `is_core.rs`
- **External physical tools (`#196`) & post-`#186` non-blocking DDL follow-ups**

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
