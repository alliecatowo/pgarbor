# Amendment: storage-encryption-at-rest-v2 (per-write CSPRNG nonces)

Date: 2026-12-28
Status: Accepted (Wave 35, Lane A; fixes `#461` Audit 1 #1, #2, #3, #21, #33)
Scope: `pgarbor-storage`, `pgarbor-branches`, `pgarbor-repl`
Supersedes: `storage-encryption-at-rest.md` §3, §4 (physical page layout)
Feature flag: `FEATURE_ENCRYPTED_PAGES` (`1 << 40`, unchanged)

## Why

The initial Wave 32 layout derived the 12-byte ChaCha20 nonce deterministically from
`(db_uuid, page_id)`. Compaction (`compact()`), aborted spills, rollbacks, and crash
recovery reused the same `page_id` under the same `(enc_key, nonce)` with different
plaintexts (two-time pad).

Because Wave 32 encryption is unreleased (pre-`v0.1.0`), physical page blocks are
upgraded immediately with fail-closed domain separation (`PGARBOR-TAG-V2`).

## Physical page layout (v2)

- Superblock slots `[0, 8192)` remain unencrypted for crash recovery and feature checks.
- For each data page write:
  - Generate a fresh 12-byte CSPRNG nonce (`PAGE_NONCE_LEN = 12`) via `fill_os_random`
    (`libc::getrandom` retry loop on Linux/Android, `libc::getentropy` on macOS/BSDs,
    `/dev/urandom` fallback on other Unix targets). Fails closed on RNG error.
  - `ciphertext = ChaCha20(enc_key, counter = 1, nonce, plaintext)` (`page_size` bytes).
  - `tag = HMAC-SHA256(mac_key, "PGARBOR-TAG-V2\0" || db_uuid || page_id.to_le_bytes() || nonce || ciphertext)` (`32` bytes).
  - Physical block layout (`page_size + 44` bytes, `PAGE_BLOCK_OVERHEAD = 44`):
    `nonce || ciphertext || tag`.
- On read, the full physical block is read and its HMAC tag is verified in constant time
  over `nonce || ciphertext` **before** decryption.
- PBKDF2 intermediates and derived subkeys are zeroized on drop with a `SeqCst` fence.

## Fail-closed boundaries

- `recovery::reidentify` returns `0A000` (`STORAGE-REIDENTIFY-ENC`) when `vfs.is_encrypted()`
  or `FEATURE_ENCRYPTED_PAGES` is set; `reflink_detach` returns an error so `Auto` falls back
  to `export_branch`.
- `backup`, `archive`, `restore`, and `pgarbor-repl` primary/standby refuse encrypted
  containers with `0A000` (`BACKUP-ENC` / `REPL-ENC`) until dedicated encrypted archive/wire
  transport is implemented.
- Existing pre-Wave-35 encrypted files using the vulnerable deterministic-nonce v1 layout
  fail HMAC authentication under `PGARBOR-TAG-V2`.
