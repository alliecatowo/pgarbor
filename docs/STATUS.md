# PGArbor Status

**Current baseline:** `parity/integration` @ `2031e2e81` (Wave 95; 41 consecutive 0/0 waves)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 95)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`14` changed lines / `52` unified diff lines) | `misc_functions` only on Run 1 (intermittent `gist` `54000` tracked in `#481`) |
| `./check` recorded corpus | **5,826 / 5,837** (`17.30s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,613 run / 12 ignored** | `8,625` total tests (`69.631s`) |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6`, Go `-race`, Python `19/19`, TC-Node `7/7`, TC-Python `9/9`, WASM `28/28`, VS Code `10/10` live, Swift build OK |

## `pgbench` Performance (Wave 95)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs under concurrent host load; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 5,190 | `2.318ms` | **1,725.5** |
| Select-only | `fsync=off, synchronous_commit=off` | 41,404 | `0.194ms` | **20,647.5** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `1.776ms` | **1,126.4** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `1.217ms` | **1,642.8** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.971ms` | **2,059.2** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `11.993ms` | **166.8** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **246** | `19` rustc + `227` clippy; 0 warnings across 18 native crates + `wasm32` |
| `guc_wired` | **333 / 400** (`83.3%`) | 50 non-applicable + 17 optional remaining |
| `large_files` | **7** | Generated/data tables (`pgarbor-pgdata`, `guc_table.rs`) |
| `large_fns` | **0** | Limit: `250` LOC |
| `allow_attrs` | **14** (`14/14` reasoned) | Across `8` distinct lints (`allow_lints=8`) |
| `unsafe_sites` | **214** | Ratcheted |
| `unimplemented_sites` | **239** (`234` prod) | **0 TLS/HTTPS `0A000` sites remain** |
| `parser_rs_loc` / `parser_nul_markers` | **521** / **36** | Down from `531` / `56` in Wave 95 (`#236`; `-53` since Wave 92!) |
| `unchecked_abs` | **24** | Across 13 files |
| `contrib_overlap` | **0** | No overlap between contrib and bundled controls |
| `ffi_syms` | **34 / 34** | C ABI surface intact |
| `version_drift` | **0** | Canonical `0.1.0-pre-alpha.5` |

## Open Priority Items (Wave 96+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. Active Wave 96 focus areas:

- **Native PG 18 parser (`#236`):** drive remaining `36` `parser_nul_markers` to **`0`** via exact-`Span` `TableLayout::syntax_markers`
- **Clippy deny tightening (`246 -> 252`):** sweep & lock `naive_bytecount` (`2`), `ref_as_ptr` (`3`), `unneeded_field_pattern` (`4`), `bool_to_int_with_if` (`21`), `rc_buffer` (`27`), `match_wildcard_for_single_variants` (`28`)
- **Hot-file modularization:** split remaining top `720-725`-LOC files (`ext_run.rs`, `sub_sync.rs`, `eval.rs`, `prune.rs`, `sequence/store.rs`, `ispell.rs`, `physical.rs`, `relsize.rs`, `view.rs`, `crypto.rs`, `ident.rs`, `pager.rs`)
- **Intermittent `gist` `54000` (`#481`):** diagnose `row id space of relation <oid> is exhausted` on next repro
- **External physical tools (`#196`) & post-`#186` non-blocking DDL follow-ups**

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
