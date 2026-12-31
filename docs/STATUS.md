# PGArbor Status

**Current baseline:** `parity/integration` @ `c63e4666a` (Wave 99; 45 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 99)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`16` diff lines) | `misc_functions` only on Run 1 (zero `gist` `#481` repro) |
| `./check` recorded corpus | **5,826 / 5,837** (`14.69s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,618 passed / 12 skipped** | `8,630` total tests (`60.518s`), `0` failed |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6` (`smoke.test.js` needs `koffi`), Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9`, WASM `28/28`, VS Code `10/10` live, Swift build OK |

## `pgbench` Performance (Wave 99)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 6,360 | `1.891ms` | **2,115.1** |
| Select-only | `fsync=off, synchronous_commit=off` | 47,673 | `0.168ms` | **23,767.7** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `2.311ms` | **865.3** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `0.964ms` | **2,075.0** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.618ms` | **3,237.7** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `10.831ms` | **184.7** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **286** | `19` rustc + `267` clippy; **0 warnings (incl. `unknown_lints`)** native + `wasm32` (`+11` locked in Wave 99) |
| Production non-generated file cap | **`< 700` LOC** | **0 prod non-gen files `> 700` LOC** (incl. both static `contrib_scripts` tables `isn.rs` & `btree_gin.rs`; max `682`) |
| `guc_wired` | **333 / 400** (`83.3%`) | 50 non-applicable + 17 optional remaining |
| `large_files` | **7** | Generated/data tables (`pgarbor-pgdata`, `guc_table.rs`) |
| `large_fns` | **0** | Limit: `250` LOC |
| `allow_attrs` | **14** (`14/14` reasoned) | Across `8` distinct lints (`allow_lints=8`) |
| `unsafe_sites` | **214** | Ratcheted |
| `unimplemented_sites` | **239** (`233` prod) | **0 TLS/HTTPS `0A000` sites remain** |
| `parser_rs_loc` / `parser_nul_markers` | **509** / **0** | `0` `\0pgarbor` sentinels & `0` legacy `\0` fallbacks in `pgarbor-sql` |
| `unchecked_abs` | **24** | All 24 audited: `0` integer overflow risks (19 `f32`/`f64`, 5 `BigDecimal`) |
| `contrib_overlap` | **0** | No overlap between contrib and bundled controls |
| `ffi_syms` | **34 / 34** | C ABI surface intact |
| `version_drift` | **0** | Canonical `0.1.0-pre-alpha.5` |

## Open Priority Items (Wave 100+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. Active Wave 100 focus areas:

- **Fix & close GH `#481` (`alloc.rs:545` + `later.rs:34`):** 12-byte `row_key(r, 0)` upper bound in `max_rowid()` catches 5-byte BRIN `[oid, 0x00]` and 5..11-byte unique `NULLS NOT DISTINCT` + `NULLS FIRST` keys; switch to 4-byte exclusive prefix bound + harden decode, and fix `relation_ranges` 14-byte upper bound
- **Tighten `NEW_FILE_LOC_LIMIT = 800 -> 700`:** split all 7 remaining `> 700`-LOC test files (`guc_system_tests.rs`, `session_utility_tests.rs`, `oci_store_tests.rs`, `sql_review_130.rs`, `oidc_tests.rs`, `security_187.rs`, `connection_tests.rs`) below `580` LOC
- **Clippy deny milestone (`286 -> 305`):** lock 10 zero-hit lints + clear 103 hits across 9 real clippy lints (0 warnings native + `wasm32`)
- **External physical tools (`#196`) & post-`#186` non-blocking DDL follow-ups**

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
