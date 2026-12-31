# PGArbor Status

**Current baseline:** `parity/integration` @ `f051cf499` (Wave 103; 49 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 103)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`16` diff lines) | `misc_functions` only on Run 1 |
| `./check` recorded corpus | **5,826 / 5,837** (`14.34s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,626 passed / 12 skipped** | `8,638` total tests (`55.472s`), `0` failed |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6` (`smoke.test.js` needs `koffi`), Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9` (`7` subtests), WASM `28/28`, VS Code `10/10` live, Swift build OK (`7.74s`) |

## `pgbench` Performance (Wave 103)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 6,040 | `1.993ms` | **2,007.4** |
| Select-only | `fsync=off, synchronous_commit=off` | 59,904 | `0.134ms` | **29,864.3** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `1.368ms` | **1,462.2** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `1.066ms` | **1,876.6** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.840ms` | **2,380.9** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `10.077ms` | **198.5** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **361** | `19` rustc + `342` clippy; **0 warnings (incl. `unknown_lints`)** native + `wasm32` (`+20` locked in Wave 103) |
| Workspace non-generated file cap | **`<= 700` LOC** | `NEW_FILE_LOC_LIMIT = 700`; max non-`main.rs` non-gen file **`661`** (`tests/it/main.rs` `694`) |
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

## Open Priority Items (Wave 104+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. Active Wave 104 focus areas:

- **P1 unchecked narrowing `.len()` casts (`u8`/`u16`/`i16` — 35 of 175 sites):** `wire/backend.rs:296,308,348,357`, `types/contrib/vector_types.rs:54,144`, `types/numeric/io.rs:434`, `types/tuple.rs:371`, `catalog/persist/pb1.rs:175,202`, `exec/copy_parse.rs:441`, `wire/oidc_jwk.rs:580`, `exec/vector_index_hnsw_build.rs:107,300`, `exec/vector_index_ivfflat.rs:39,68,118,292,300,302,399`
- **Clippy deny tightening (`361 -> 381`):** probe 20 verified default-`deny` `clippy 0.1.97` lints (`ifs_same_cond`, `impl_hash_borrow_with_str_and_bytes`, `inherent_to_string_shadow_display`, `inline_fn_without_body`, `invisible_characters`, `iter_next_loop`, `iter_skip_zero`, `match_str_case_mismatch`, `min_max`, `mistyped_literal_suffixes`, `non_octal_unix_permissions`, `nonsensical_open_options`, `option_env_unwrap`, `possible_missing_comma`, `read_line_without_trim`, `recursive_format_impl`, `self_assignment`, `transmute_null_to_fn`, `unit_hash`, `unit_return_expecting_ord`)
- **Remaining `655–661` LOC files (26 files):** `numeric/funcs.rs` (661), `ddl/alter_column.rs` (661), `repl_proto.rs` (660), `scalar/float.rs` (660), `optimizer/joinrels.rs` (660), `ddl/partitioned.rs` (660), `stmt_log_tests.rs` (659), `datetime/decode_fields.rs` (659), `modify_exec.rs` (659), `doctor.rs` (659), `vector_index_hnsw_build.rs` (659)
- **Pre-existing Wave 103 Auditor B P2s:** `vector_index_meta.rs:111,113`, `vector_metrics.rs:388`, `standby.rs:134-148` partial loop append
- **External physical tools (`#196`) & post-`#186` non-blocking DDL follow-ups**

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
