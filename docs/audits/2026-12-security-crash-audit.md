# Security & Crash-Recovery Audit (Wave 29)

- **Baseline revision:** `dd27bf71c` (Wave 29, PR `#434`, PostgreSQL 18.7 compat)
- **Live binary audited:** `pgarbor-wave29` (macOS arm64, Mach-O 64-bit, `88,491,680` bytes unstripped)
- **Scope:** Wire TLS/auth/HBA/SCRAM, RLS enforcement, privilege gating across all 52 bundled extensions, `pgcrypto` constant-time analysis, dual-slot CoW superblock crash model, and live `SIGKILL` (`kill -9`) torture testing.

## 1. Executive Summary

PGArbor's Wave 29 security and durability foundation is materially stronger than a typical pre-alpha database engine:

- **Wire TLS** uses `rustls 0.23.49` with `aws-lc-rs`, TLSv1.2/TLSv1.3, direct ALPN negotiation (`sslnegotiation=direct`), live `pg_stat_ssl` reporting, mutual TLS (`verify-ca`/`verify-full`), and strict PEM CRL chain validation (with session resumption disabled whenever CRL checking is enabled).
- **Host access control & SCRAM** enforce ordered immutable HBA rules with fail-closed default deny, `SCRAM-SHA-256-PLUS` certificate channel binding, constant-time proof comparison, and mock SCRAM verifiers for unknown roles.
- **52 bundled PG 18.7 extensions** are live-verified, with Wave 29's new inspection/surgery modules (`pageinspect`, `pg_surgery`, `pg_walinspect`, `pg_logicalinspect`) gated behind superuser, owner, or `pg_read_server_files` role checks matching PostgreSQL 18.7.
- **Live `SIGKILL` (`kill -9`) crash-recovery torture** (`tests/apps/crash_torture.py`, 5 rounds under `fsync=on, synchronous_commit=on, max_prepared_transactions=16`) passed **5/5 rounds**, verifying **1,136 committed transactions (0 lost)**, **512 must-not-exist rows (0 ghosts)**, **2 mid-flight in-doubt 2PC transactions recovered & rolled back cleanly**, **`doctor` exit code 0 in every round**, **0 leaked rows on secondary branch**, and **`recall@5 = 1.0000` (distance-exact) `pgvector` HNSW KNN** after every crash.
- **Main remaining crypto hardening gap:** Although `pgcrypto`'s modular exponentiation (`power()`) already uses a constant-time Montgomery ladder, PKCS#1 v1.5 unpadding, pre-Montgomery `BigUint` modulo reduction, ElGamal decryption arithmetic, RSA blinding, and secret-buffer zeroization still need hardening.

## 2. Wire Transport, Auth, HBA & SCRAM

| Control | Implementation | Verified Behavior | Remaining Gap |
| --- | --- | --- | --- |
| TLSv1.2 / TLSv1.3 | `crates/pgarbor-wire/src/tls.rs` (`rustls 0.23.49`, `aws-lc-rs`) | Mandatory encryption when `ssl=on`; plaintext refused; `sslnegotiation=direct`; `pg_stat_ssl` reports negotiated version/cipher/bits/DN/serial | Non-loopback plaintext still requires explicit CLI override; certificate rotation requires listener restart |
| Mutual TLS (mTLS) | `crates/pgarbor-wire/src/tls.rs` (`permits_role`) | `verify-ca` and `verify-full` (single case-sensitive CN match); dedicated client CA | Role maps (`pg_ident.conf`) not implemented |
| CRL revocation | `crates/pgarbor-wire/src/tls.rs` (`revocation_lists`) | Rejects empty, expired, future-dated, and duplicate-issuer CRLs at startup; disables TLS session resumption when active | No live CRL directory watch/reload; no OCSP |
| HBA rules | `crates/pgarbor-wire/src/hba.rs` | Parses full file before bind; immutable `Arc<[Record]>` shared across branch listeners; first match wins; explicit reject & default deny | Quoted names, role groups, hostnames, regexes, includes, and line continuations return `WIRE-18` (`0A000`); `config.rs` has `reload_hba()` API, while CLI docs still state restart is required |
| SCRAM-SHA-256 / PLUS | `crates/pgarbor-wire/src/scram.rs`, `auth.rs` | Offers `SCRAM-SHA-256-PLUS` first over supported TLS certs; `equal()` uses XOR-fold constant-time comparison; `mock_verifier()` resists username enumeration | Only SHA-256/384/512 RSA/ECDSA certs expose PLUS channel binding |

### Live driver verification (Wave 29)
- `tests/apps/driver_matrix.py`: **10 / 10 PASS** (TLSv1.3 `sslmode=require`, `verify-ca`, `verify-full`, `pg_stat_ssl`, server-side cursors, COPY IN/OUT, extended/prepared, savepoints, `LISTEN`/`NOTIFY`, advisory locks, bidirectional `pg_dump` roundtrip).

## 3. Row-Level Security (RLS)

RLS policy binding and enforcement are wired across query and DML entry points:
- Policy DDL: `crates/pgarbor-sql/src/binder/ddl_policy.rs` (`CREATE`/`ALTER`/`DROP POLICY`).
- Role bypass: `BYPASSRLS` role option in `crates/pgarbor-sql/src/binder/ddl_alter_other.rs`.
- `COPY` path: `crates/pgarbor-sql/src/binder/copy.rs` rewrites `COPY` on RLS tables through `SELECT ... FROM ONLY t` so policies execute identically to PostgreSQL.
- `MERGE` path: `crates/pgarbor-sql/src/binder/merge.rs` applies `SELECT`, `UPDATE`, and `DELETE` quals and `WITH CHECK OPTION` predicates.
- Auto-updatable views: `crates/pgarbor-sql/src/binder/target_table.rs`.

## 4. Privilege Gating Across 52 Bundled Extensions

Wave 29 ships **52 bundled PostgreSQL 18.7 extensions** (verified live via `SELECT count(*) FROM pg_available_extensions;` on `pgarbor-wave29`). Extension installation in `crates/pgarbor-catalog/src/ddl/contrib.rs` follows PostgreSQL's `execute_extension_script` `trusted` flag model.

Key privilege-gating points verified in code:

- **`pageinspect 1.12`** (`crates/pgarbor-exec/src/contrib_inspect.rs`): all raw/index inspection entry points call `require_superuser(cx, ...)` (`get_raw_page`, `page_header`, `heap_page_items`, `bt_metap`, `bt_page_stats`, `bt_page_items`, `fsm_page_contents`, `brin_metapage_info`, `hash_metapage_info`, `gist_page_opaque_info`). Safe bounds-checked little-endian decoders synthesize deterministic 8192-byte PG pages without reading host memory or raw container offsets.
- **`pg_surgery 1.0`** (`crates/pgarbor-exec/src/contrib_inspect.rs:384`): `heap_force_kill` and `heap_force_freeze` enforce `graph.is_superuser(me) || graph.has_privs_of_role(me, owner)?` alongside TID array and `relkind` validation.
- **`pg_walinspect 1.1` & `pg_logicalinspect 1.0`**: privilege-gated with `pg_read_server_files` role grants matching PG 18.7; `pg_walinspect` returns honest empty sets for the WAL-less CoW engine and `pg_logicalinspect` validates `%X-%X.snap` filenames strictly (returning `58P01` on missing snapshot files with no path traversal).
- **Server file functions** (`crates/pgarbor-catalog/src/sysfuncs/server_files.rs`): require `pg_read_server_files` and avoid exposing host files outside PGArbor's architecture boundary.
- **Branch admin SQL functions** (`crates/pgarbor-catalog/src/sysfuncs/session_fns.rs:240`): `pgarbor_create_branch`, `pgarbor_rename_branch`, `pgarbor_delete_branch`, `pgarbor_reset_branch`, `pgarbor_reset_branch_to_snapshot`, and `pgarbor_create_snapshot` require superuser or database owner (`has_privs_of_role(current_user, db_owner)`) and refuse to run inside a transaction block.
- **Observability views**: `pg_stat_ssl` / `pg_stat_activity` (`crates/pgarbor-catalog/src/sysfuncs/backends.rs:41`) scope visible sessions to role privilege or `pg_read_all_stats`.
- **MCP read-only mode**: `pgarbor mcp --read-only` refuses writes, branch creation/reset, and `pgarbor_branch_ephemeral_query`.

> **Audit note on `contrib.rs` `trusted` annotations:** Most extension specs explicitly declare `trusted: false` (26 explicit `trusted: false` lines; 1 base/default `trusted: true` template). A full per-extension audit verifying every one of the 52 entries matches PG 18.7's `trusted` flag should be kept as a regression test.

## 5. Cryptography Audit (`pgcrypto` & `supabase`)

### Already hardened
- `crates/pgarbor-types/src/contrib/supabase.rs:32`: `pgjwt` uses constant-time byte-slice equality for HMAC-SHA256/384/512 verification.
- `crates/pgarbor-types/src/contrib/pgcrypto/pgp/key.rs:95-190`: `power()` **already implements** a constant-time Montgomery ladder using CIOS multiplication (`mont_mul`), branchless conditional swap (`ct_cswap`), and branchless conditional subtraction (`ct_sub_if_ge`) over fixed-width `u64` limb arrays, with unit test `ct_power_matches_biguint_modpow`.

### Remaining hardening findings
| ID | Severity | Location | Finding | Remediation |
| --- | --- | --- | --- | --- |
| CR-1 | Medium | `crates/pgarbor-types/src/contrib/pgcrypto/pgp/key.rs:365-386` | `Key::unwrap()` performs early-returning, message-differentiating PKCS#1 v1.5 checks (`check_eme_pkcs1_v15 failed`, `pubenc cksum failed`, `incorrect session key length`). Exposing decrypted oracle errors enables Bleichenbacher-style timing/error probing on untrusted ciphertexts. | Constant-time PKCS#1 v1.5 unpadding + unified error return path (and suppress detailed `say` oracle messages in non-debug/untrusted contexts). |
| CR-2 | Low–Med | `crates/pgarbor-types/src/contrib/pgcrypto/pgp/key.rs:141-145` | `base % modulus` uses variable-time `num_bigint::BigUint` division before Montgomery conversion; `exp_limbs = k.max(exp.len())` leaks exponent limb length when `exponent > modulus`. | Perform Barrett/Montgomery reduction without variable-time `BigUint` `%` and pad `exp_limbs` to the modulus limb size or caller-specified bit cap. |
| CR-3 | Low–Med | `crates/pgarbor-types/src/contrib/pgcrypto/pgp/key.rs:339-352` | ElGamal `unwrap()` computes `c2 * inverse % p` via variable-time `BigUint` ops and unblinded Fermat inverse (`power(&shared, &(p - 2), &p)`); RSA `unwrap()` computes `c^d mod n` directly without ciphertext blinding or CRT masking. | Add random multiplicative RSA blinding (`(r^e * c)^d * r^-1 mod n`) and blind ElGamal inversion in Montgomery space. |
| CR-4 | Low | `crates/pgarbor-types/src/contrib/pgcrypto/pgp/key.rs` | Secret key material buffers (`exp`, `r0`, `r1`, `tmp`, `scratch`, `plain`) are plain `Vec<u64>` / `Vec<u8>` without explicit zeroization on drop. | Zeroize sensitive buffers before drop (minimal zero-dep wipe helper or `zeroize`). |

## 6. Copy-on-Write Superblock Crash Model

PGArbor's storage container (`crates/pgarbor-storage/src/format/superblock.rs`, `container/recovery.rs`) is WAL-less by construction:

- **Dual superblock slots:** Two 4096-byte slots sit at file offsets `0` and `4096`.
- **Slot encoding (92 meaningful bytes, little-endian):** `PGARBOR\0` magic (`0..8`), `format_version=1` (`8..12`), `feature_flags` (`16..24`), `page_size` (`24..28`, power of two in `4096..=65536`), `db_uuid` (`32..48`), `commit_seq >= 1` (`48..56`), `directory_root` (`56..64`), `page_count` (`64..72`), `freelist_root` (`72..80`, 0 in v1), `created_unix_ms` (`80..88`), `crc32c(bytes[0..88])` (`88..92`), zero-padded to 4096 bytes.
- **Atomic commit protocol:** Every commit writes all new pages **without overwriting any reachable page**, syncs data under `fsync=on`, writes the **inactive** superblock slot with `commit_seq + 1`, and syncs the slot.
- **Crash recovery:** On reopen after crash/power loss, recovery validates both slots' magic, invariants, and `crc32c`, chooses the highest valid `commit_seq`, and treats any bytes past `page_count` as an unacknowledged tail. **No log replay is required.**

### Model assumptions & residual risks
- Filesystem/device honors `fsync`/`fdatasync` ordering (barriers against torn writes of the inactive superblock slot are protected by `crc32c` + the intact previous slot).
- Power-loss simulation with reordered/dropped sectors beyond `SIGKILL` (e.g., `dm-flakey` / fault-injected `Vfs`) should be run in CI alongside process `SIGKILL` tests to exercise torn-slot corruption paths.

## 7. Live `SIGKILL` (`kill -9`) Crash-Recovery Torture Results

Executed against `pgarbor-wave29` using `tests/apps/crash_torture.py` (`--rounds 5`, `-c fsync=on -c synchronous_commit=on -c max_prepared_transactions=16`, seed `20261228`):

- **Concurrent workload per round:** 4 writer threads (explicit `BEGIN`/`COMMIT`), 1 savepoint/rollback client (`SAVEPOINT` + `ROLLBACK TO SAVEPOINT` + full `ROLLBACK`), 1 2PC client (`PREPARE TRANSACTION` + alternating `COMMIT PREPARED` / `ROLLBACK PREPARED`), 1 `VACUUM ct_ledger` + `pgvector` HNSW updater (`UPDATE ct_vectors`).
- **Mid-flight termination:** Real `os.kill(pid, signal.SIGKILL)` (`kill -9`) after `0.49–0.78 s` of active traffic per round.
- **Post-crash checks every round:** `pgarbor doctor --json` (must exit 0), secondary branch (`ct_secondary`) sentinel + zero-leak check while quiescent, server restart, full ledger invariant check (committed + must-not-exist), `pg_prepared_xacts` inspection & cleanup, `ct_vectors_hnsw` index presence + distance-exact KNN check.

| Round | Killed PID | Flight (s) | Restart (ms) | New Committed (2PC) | New Must-Not-Exist | In-Doubt 2PC Recovered | `doctor` rc | `ct_secondary` Leaked Rows | HNSW KNN | Status |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |
| 1 | 7846 | 0.539 | 29.29 | 200 (18) | 91 | 0 | 0 | 0 | `recall@5=1.0000` (exact) | PASS |
| 2 | 7867 | 0.487 | 28.31 | 183 (17) | 82 | 0 | 0 | 0 | `recall@5=1.0000` (exact) | PASS |
| 3 | 7882 | 0.784 | 29.14 | 276 (25) | 126 | 1 | 0 | 0 | `recall@5=1.0000` (exact) | PASS |
| 4 | 7897 | 0.569 | 29.41 | 197 (18) | 89 | 0 | 0 | 0 | `recall@5=1.0000` (exact) | PASS |
| 5 | 7929 | 0.783 | 28.28 | 280 (25) | 124 | 1 | 0 | 0 | `recall@5=1.0000` (exact) | PASS |

**Totals across 5 rounds:**
- **Committed transactions verified:** **1,136** (`regular=831`, `savepoint_outer=202`, `2pc=103`) — **0 lost**.
- **Must-not-exist rows verified absent:** **512** (`rollback=202`, `savepoint=207`, `2pc_rollback=103`) — **0 ghosts**.
- **In-flight ambiguous rows at crash instant:** 28 (unacknowledged before `SIGKILL`).
- **In-doubt 2PC transactions surviving `SIGKILL`:** **2** (Rounds 3 and 5) — present in `pg_prepared_xacts` after restart and rolled back cleanly via `ROLLBACK PREPARED`.
- **Concurrent maintenance:** **49** `VACUUM ct_ledger` runs, **156** `pgvector` HNSW updates.
- **Cold startup (`init` + `serve` ready):** `45.36 ms`; **idle RSS:** `11,952 KB` (~11.7 MiB).
- **`crash_torture.py --self-test`:** PASS (7/7 checks).

This complements the earlier Wave 5 180s stress test (24,549 txns, 2,464 checks, 2,038 vacuums, 720 snapshots, 0 differing tables after `kill -9`).

## 8. Prioritized Hardening Backlog

1. **P1 — Wire `reload_hba()` to SIGHUP / `pg_reload_conf()`** and document live reload once tested end-to-end.
2. **P1 — Fix CR-1 (PKCS#1 v1.5 constant-time unpadding & unified error path)** in `pgcrypto`.
3. **P2 — Fix CR-2 / CR-3 / CR-4** (blinded RSA/ElGamal decrypt, pre-Montgomery reduction, buffer zeroization).
4. **P2 — Add torn-sector / reordered-write VFS fault test** covering dual-slot superblock recovery beyond `SIGKILL`.
5. **P2 — Add automated regression test** asserting PG 18.7 `trusted` flag parity for all 52 bundled extensions.
6. **P2 — `pg_ident.conf` role maps & CRL directory reload** for enterprise mTLS deployments.
