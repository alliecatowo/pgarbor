# PGArbor Status

**Current baseline:** `parity/integration` @ `9681b048e` (Wave 97; 43 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 97)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`16` diff lines) | `misc_functions` only on Run 1 (zero `gist` `#481` repro) |
| `./check` recorded corpus | **5,826 / 5,837** (`15.59s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,618 passed / 12 skipped** | `8,630` total tests (`70.428s`), `0` failed |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6` (`smoke.test.js` needs `koffi`), Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9`, WASM `28/28`, VS Code `10/10` live, Swift build OK |

## `pgbench` Performance (Wave 97)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 5,615 | `2.144ms` | **1,866.0** |
| Select-only | `fsync=off, synchronous_commit=off` | 44,487 | `0.180ms` | **22,235.9** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `1.219ms` | **1,640.4** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `0.882ms` | **2,267.1** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.821ms` | **2,434.7** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `10.376ms` | **192.8** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **264** | `19` rustc + `245` clippy; **0 warnings (incl. `unknown_lints`)** native + `wasm32` (`+12` locked in Wave 97) |
| Non-generated non-test file cap | **`< 700` LOC** | **All `1,738` files `< 700` LOC** (max `699`: `catalog/src/drop.rs`) |
| `guc_wired` | **333 / 400** (`83.3%`) | 50 non-applicable + 17 optional remaining |
| `large_files` | **7** | Generated/data tables (`pgarbor-pgdata`, `guc_table.rs`) |
| `large_fns` | **0** | Limit: `250` LOC |
| `allow_attrs` | **14** (`14/14` reasoned) | Across `8` distinct lints (`allow_lints=8`) |
| `unsafe_sites` | **214** | Ratcheted |
| `unimplemented_sites` | **239** (`233` prod) | **0 TLS/HTTPS `0A000` sites remain** |
| `parser_rs_loc` / `parser_nul_markers` | **509** / **0** | Down from `513` / `0` in Wave 96 (`0` `\0pgarbor` sentinels remain in `pgarbor-sql`!) |
| `unchecked_abs` | **24** | Across 13 files |
| `contrib_overlap` | **0** | No overlap between contrib and bundled controls |
| `ffi_syms` | **34 / 34** | C ABI surface intact |
| `version_drift` | **0** | Canonical `0.1.0-pre-alpha.5` |

## Open Priority Items (Wave 98+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. Active Wave 98 focus areas:

- **Clippy deny tightening (`264 -> 275`):** lock 6 zero-hit real lints + sweep `error_impl_error` (`1`), `float_cmp_const` (`1`), `suspicious_operation_groupings` (`27`), `semicolon_if_nothing_returned` (`42`), `unnested_or_patterns` (`63`)
- **Remaining internal `\0` sentinels:** clean legacy fallbacks (`schema_elements.rs:159`, `binder/target.rs:450`), evaluate `nesting.rs:44` `PARENTHESIZED`
- **Drive top files `690–699` LOC below `580` LOC** across all 5 disjoint lanes (`drop.rs`, `explain_expr.rs`, `explain_dml_output.rs`, `context.rs`, `parser_rewrite_query_gen.rs`, `ir/query.rs`, etc.)
- **Intermittent `gist` `54000` (`#481`):** diagnose `row id space of relation <oid> is exhausted` on next repro
- **External physical tools (`#196`) & post-`#186` non-blocking DDL follow-ups**

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
