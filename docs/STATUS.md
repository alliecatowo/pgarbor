# PGArbor Status

**Current baseline:** `parity/integration` @ `fd30028a2` (Wave 102; 48 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 102)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`16` diff lines) | `misc_functions` only on Run 1 |
| `./check` recorded corpus | **5,826 / 5,837** (`13.49s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,624 passed / 12 skipped** | `8,636` total tests (`56.426s`), `0` failed |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6` (`smoke.test.js` needs `koffi`), Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9`, WASM `28/28`, VS Code `10/10` live, Swift build OK |

## `pgbench` Performance (Wave 102)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 6,625 | `1.816ms` | **2,202.4** |
| Select-only | `fsync=off, synchronous_commit=off` | 59,578 | `0.135ms` | **29,683.9** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `1.043ms` | **1,917.7** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `0.787ms` | **2,541.4** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.617ms` | **3,243.4** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `10.240ms` | **195.3** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **341** | `19` rustc + `322` clippy; **0 warnings (incl. `unknown_lints`)** native + `wasm32` (`+17` locked in Wave 102) |
| Workspace non-generated file cap | **`<= 700` LOC** | `NEW_FILE_LOC_LIMIT = 700`; max non-`main.rs` non-gen file **`669`** (`tests/it/main.rs` `694`) |
| `guc_wired` | **333 / 400** (`83.3%`) | 50 non-applicable + 17 optional remaining |
| `large_files` | **7** | Generated/data tables only (`pgarbor-pgdata`, `guc_table.rs`) |
| `large_fns` | **0** | Limit: `250` LOC |
| `allow_attrs` | **14** (`14/14` reasoned) | Across `8` distinct lints (`allow_lints=8`) |
| `unsafe_sites` | **207** | Ratcheted |
| `unimplemented_sites` | **239** (`233` prod) | **0 TLS/HTTPS `0A000` sites remain** |
| `parser_rs_loc` / `parser_nul_markers` | **509** / **0** | `0` `\0pgarbor` sentinels & `0` legacy `\0` fallbacks in `pgarbor-sql` |
| `unchecked_abs` | **24** | All 24 audited: `0` integer overflow risks (19 `f32`/`f64`, 5 `BigDecimal`) |
| `contrib_overlap` | **0** | No overlap between contrib and bundled controls |
| `ffi_syms` | **34 / 34** | C ABI surface intact |
| `version_drift` | **0** | Canonical `0.1.0-pre-alpha.5` |

## Open Priority Items (Wave 103+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. Active Wave 103 focus areas:

- **P1 unchecked narrowing `.len()` casts:** `varlena.rs` (11 sites incl. bitfield packing), `repl/meta.rs:82`, `repl/protocol.rs:265,267,270`, `repl/standby.rs:137`, `btree/node_write.rs:261,267,269`, `vector_index_codec.rs:64,104`, `vector_index_hnsw_build.rs:441`, `vector_types.rs:54,144`, `tsearch/vector.rs:159,163`
- **Clippy deny tightening (`341 -> 360+`):** probe 20 verified real `clippy 0.1.97` lints (`if_let_mutex`, `let_underscore_lock`, `inverted_saturating_sub`, `panicking_overflow_checks`, `impossible_comparisons`, `redundant_comparisons`, `enum_clike_unportable_variant`, `iterator_step_by_zero`, `modulo_one`, `unsound_collection_transmute`, `wrong_transmute`, `zst_offset`, `almost_complete_range`, `non_canonical_partial_ord_impl`, `non_canonical_clone_impl`, `mutable_key_type`, `iter_out_of_bounds`, `misnamed_getters`, `precedence`, `panic_in_result_fn`)
- **Remaining `660–669` LOC files (26 files):** `role_txn.rs` (669), `cte_search.rs` (668), `analyze/mod.rs` (668), `json/srf.rs` (667), `dml_insert_encode.rs` (667), `catalog_dml.rs` (667), etc.
- **External physical tools (`#196`) & post-`#186` non-blocking DDL follow-ups**

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
