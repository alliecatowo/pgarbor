# PGArbor Status

**Current baseline:** `parity/integration` @ `f1a3d6103` (Wave 104; **50 consecutive 0/0 waves**)
**License:** `PolyForm-Small-Business-1.0.0` (see [`LICENSE`](../LICENSE) and [`LICENSING.md`](../LICENSING.md) for earlier MIT/Apache grants)
**Roadmap:** [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) · **Architecture:** [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)

## Verified PG 18.7 Parity & Suite Numbers (Wave 104)

| Suite | Result | Notes |
|---|---|---|
| PG 18.7 `isolation` | **130 / 130** (`0` diff lines) | Matches pinned PostgreSQL 18.7 oracle |
| PG 18.7 `regress` | **234 / 235** (`16` diff lines) | `misc_functions` only on Run 1 |
| `./check` recorded corpus | **5,826 / 5,837** (`13.56s`) | 9 oracle-unrecordable + 2 macOS float last-digit diffs (`doc-functions-math`); 0 regressions |
| Bundled extensions | **52 / 52** | `tests/apps/test_all_extensions.py` |
| Drop-in / compatibility matrix | **49 / 49** | `tests/apps/dropin_tools_matrix.py` |
| Rust workspace (`nextest`) | **8,630 passed / 12 skipped** | `8,642` total tests (`56.851s`), `0` failed |
| SDK / editor suites | **8 / 8 PASS** | Node unit `6/6` (`smoke.test.js` needs `koffi`), Go `-race` (`84.7x`), Python `19/19`, TC-Node `7/7`, TC-Python `9/9` (`7` subtests), WASM `28/28`, VS Code `10/10` live, Swift build OK (`4.26s`) |

## `pgbench` Performance (Wave 104)

> **Durability disclosure & provenance:** Measured via `tests/apps/dropin_tools_matrix.py --pgarbor-bin` against local PostgreSQL 18.7 `pgbench` over loopback TCP (smoke runs; exact tx counts below). Non-durable rows use `fsync=off, synchronous_commit=off` (comparable to `fsync=off, synchronous_commit=off` PG 18.7). The durable row uses `fsync=on, synchronous_commit=on` and is **not** apples-to-apples against non-fsync PG 18.7.

| Workload / Mode | Durability Setting | Tx | Avg Latency | TPS |
|---|---|---:|---:|---:|
| TPC-B (default) | `fsync=off, synchronous_commit=off` | 7,022 | `1.714ms` | **2,333.8** |
| Select-only | `fsync=off, synchronous_commit=off` | 61,736 | `0.130ms` | **30,761.4** |
| `-M simple` | `fsync=off, synchronous_commit=off` | 100 | `1.155ms` | **1,731.5** |
| `-M extended` | `fsync=off, synchronous_commit=off` | 100 | `0.740ms` | **2,703.3** |
| `-M prepared` | `fsync=off, synchronous_commit=off` | 100 | `0.655ms` | **3,054.7** |
| TPC-B (durable) | `fsync=on, synchronous_commit=on` | 40 | `10.180ms` | **196.5** |

## Code Health Ratchets (`scripts/code_health_baseline.json`)

| Metric | Value | Notes |
|---|---|---|
| `Cargo.toml` denies | **381** | `19` rustc + `362` clippy; **0 warnings (incl. `unknown_lints`)** native + `wasm32` (`+20` locked in Wave 104) |
| Workspace non-generated file cap | **`<= 700` LOC** | `NEW_FILE_LOC_LIMIT = 700`; max non-test non-gen **`654`**, max non-`main.rs` non-gen **`656`** (`tests/it/main.rs` `694`) |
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

## Open Priority Items (Wave 105+)

See [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md) for the full issue-by-issue tracker. Active Wave 105 focus areas:

- **Clippy deny tightening (`381 -> 401`):** probe 4 remaining default-`deny` `correctness` lints (`async_yields_async`, `deprecated_semver`, `lint_groups_priority`, `useless_attribute`) + 16 high-signal `suspicious` lints (`await_holding_invalid_type`, `cast_enum_constructor`, `confusing_method_to_numeric_cast`, `declare_interior_mutable_const`, `drop_non_drop`, `duplicate_mod`, `infallible_try_from`, `let_underscore_future`, `macro_metavars_in_unsafe`, `missing_transmute_annotations`, `octal_escapes`, `permissions_set_readonly_false`, `print_in_format_impl`, `rc_clone_in_vec_init`, `repeat_vec_with_capacity`, `unconditional_recursion`)
- **Remaining `648–656` LOC split targets:** tests (`wave3_apps_pgdump.rs`, `wave23_contrib_parity.rs`, `sql_rules.rs` `656`, `sql_triggers.rs` `655`) + prod (`node_gather_op.rs` `654`, `tuple_decode.rs` `653`, `joinpath.rs` `653`, `core/session.rs` `653`, `compare.rs` `651`, `expr_func.rs` `651`, `snapshot/core.rs` `651`, `ext_opclass.rs` `651`, etc.)
- **Wave 104 Audit P2 follow-ups:** `numeric/io.rs` `nd` signed `int16` (`32,767`) parity, `vector_index_ivfflat.rs` hoist `info.lists` check above `ivfflat_delete_id`, `standby.rs` `MAX_REPL_FRAME_LEN` vs `u32::MAX` check & I/O rollback, `backend.rs` deduplicate shadowed inner messages, `parser_extra_txn*.rs` misplaced `///` docs
- **External physical tools (`#196`) & post-`#186` non-blocking DDL follow-ups**

## Key References

- Historical parity logs: [`docs/PARITY.md`](PARITY.md)
- Complete roadmap & open issues: [`docs/COMPLETE_ROADMAP.md`](COMPLETE_ROADMAP.md)
- Architecture & crate contracts: [`contracts/ARCHITECTURE.md`](../contracts/ARCHITECTURE.md)
- Upgrading & format compatibility: [`docs/upgrading.md`](upgrading.md)
