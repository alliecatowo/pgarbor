# Amendment: storage-encryption-at-rest

Date: 2026-12-28
Status: Accepted (Wave 32, Lane 5)
Scope: `pgarbor-storage`
Feature flag: `FEATURE_ENCRYPTED_PAGES`

## 1. Superblock feature flag (fail closed)

- `FEATURE_ENCRYPTED_PAGES: u64 = 1 << 40` is added to `KNOWN_FEATURES` inside
  `FEATURE_REQUIRED_MASK` (`0xFFFF_FFFF_0000_0000`).
  - Note: bits `32..=39` are already assigned to earlier v1 amendments (`FEATURE_ROW_PLACEMENT`
    is `1 << 32`, through `FEATURE_HISTORY_RECLAIM` at `1 << 39`), so `FEATURE_ENCRYPTED_PAGES`
    occupies bit `40`, the next unused required feature bit.
- The superblock slot layout (`bytes[0..88]`, CRC32C at `88..92`, zero padding `92..4096`) is
  unchanged.
- `Superblock::new_empty` does **not** set `FEATURE_ENCRYPTED_PAGES`, preserving 100% compatibility
  with existing unencrypted v1 containers.
- When a valid superblock slot is written through `EncryptedVfs`, `EncryptedFile` sets
  `FEATURE_ENCRYPTED_PAGES` in `feature_flags` (and recomputes CRC32C over `bytes[0..88]`) before
  writing the slot to the underlying `FileIo`. Older builds that omit bit `40` from
  `KNOWN_FEATURES` fail closed in `choose_slot` rule 1 with SQLSTATE `XX001`
  (`requires unsupported features 0x0000010000000000`) even when the other slot is valid.
- Note: `Container` remains unaware of `EncryptedVfs`, so right after `Container::create_with` or
  `WriteTxn::commit`, the on-disk slots always carry `FEATURE_ENCRYPTED_PAGES`, while the cached
  in-memory `Container::superblock()` reflects the bit upon reopen.

## 2. Key derivation

- `EncryptionKey` wraps a 32-byte (`ENCRYPTION_KEY_LEN = 32`) master key with:
  - `EncryptionKey::from_raw([u8; 32])` for caller-supplied 256-bit keys.
  - `EncryptionKey::from_passphrase(passphrase, salt, iterations)` and
    `EncryptionKey::from_passphrase_default(passphrase, salt)` using PBKDF2-HMAC-SHA256
    (RFC 2898 / RFC 6070 PRF construction; verified against RFC 7914 §11 and SHA-256 test
    vectors). Default iteration count: `DEFAULT_PBKDF2_ITERATIONS = 100_000`; `iterations == 0`
    is rejected.
- `EncryptionKey` implements a redacted `fmt::Debug` (never prints key bytes) and `Drop`
  zeroization using `std::ptr::write_volatile` followed by `compiler_fence(Ordering::SeqCst)`.
- Subkey derivation binds each database's `db_uuid` with explicit domain separation via SHA-256:
  - `enc_key = SHA-256("PGARBOR-ENC-V1\0" || master_key || db_uuid)`
  - `mac_key = SHA-256("PGARBOR-MAC-V1\0" || master_key || db_uuid)`
  Derived subkeys and intermediate HMAC padding buffers are zeroized on drop.

## 3. Per-page authenticated encryption (Encrypt-then-MAC)

- Uses pure constant-time Rust implementations built solely on `pgarbor-storage`'s existing `sha2`
  dependency (zero new crate dependencies):
  - RFC 8439 ChaCha20 block & stream cipher (initial counter = `1`).
  - RFC 2104 / RFC 4231 HMAC-SHA256 with `PAGE_MAC_LEN = 32`.
  - Branchless constant-time tag comparison (`ct_eq`).
- For logical page index `idx = (logical_offset - 8192) / page_size` and 1-based
  `page_id = idx + 1`:
  - `nonce = SHA-256("PGARBOR-NONCE-V1\0" || db_uuid || page_id.to_le_bytes())[0..12]`
  - `ciphertext = ChaCha20(enc_key, counter = 1, nonce, plaintext)` (`page_size` bytes)
  - `tag = HMAC-SHA256(mac_key, "PGARBOR-TAG-V1\0" || db_uuid || page_id.to_le_bytes() || ciphertext)`
    (`32` bytes)
  - Physical block layout (`page_size + 32` bytes): `ciphertext || tag`.
- On read, the full physical block is read and its HMAC tag is verified in constant time **before**
  any decryption occurs. Wrong keys, swapped pages, cross-database page transplantation, truncated
  blocks, or any single-bit flip in ciphertext or tag fail closed with `io::ErrorKind::InvalidData`.

## 4. `EncryptedVfs<V: Vfs>` offset mapping and lifecycle

- Superblock area `[0, 8192)` (both 4096-byte slots) stays unencrypted for crash recovery,
  dual-slot selection, and required-feature detection. Non-valid slot images (e.g., empty slots or
  simulated torn writes) pass through verbatim.
- Logical data pages at `offset >= 8192` map bijectively on exact page boundaries:
  - `logical_offset = 8192 + idx * page_size`
  - `physical_offset = 8192 + idx * (page_size + 32)`
- `FileIo::len()`:
  - `physical_len <= 8192` returns `physical_len`.
  - `physical_len > 8192` derives `(db_uuid, page_size)` from the valid superblock slots (failing
    closed with `InvalidData` if neither slot is valid or if `FEATURE_ENCRYPTED_PAGES` is unset).
    For `tail = physical_len - 8192`, `full = tail / (ps + 32)`, `rem = tail % (ps + 32)`:
    - If `rem == 0`: `logical_len = 8192 + full * ps`.
    - If `rem > 0`: `logical_len = 8192 + full * ps + rem.min(ps - 1)`, so a truncated MAC tag
      still reports strictly less than `committed_len` while an uncommitted tail past `committed_len`
      remains visible to recovery truncation.
- `FileIo::set_len(logical_len)`:
  - `logical_len <= 8192` forwards verbatim (and clears cached crypto metadata when `0`).
  - `logical_len > 8192` requires `(logical_len - 8192) % page_size == 0` (otherwise returns
    `io::ErrorKind::InvalidInput`) and truncates the underlying file to
    `8192 + ((logical_len - 8192) / page_size) * (page_size + 32)`.
- Partial reads inside `[8192, ..)` authenticate the full covering physical page block(s) before
  returning the requested slice. Writes at `>= 8192` must be page-aligned; unaligned writes fail
  with `io::ErrorKind::InvalidInput`.
- `FileIo::punch_hole` returns `ErrorKind::Unsupported` (zeroing holes would break ciphertext and
  MAC integrity).
- `Vfs::is_encrypted(&self) -> bool` (default `false`) identifies encrypting wrappers
  (`EncryptedVfs` returns `true`, and `impl<V: Vfs + ?Sized> Vfs for Arc<V>` delegates all `Vfs`
  methods including `is_encrypted`).
- `FileIo::set_crypto_identity(&self, db_uuid, page_size)` (default no-op) allows
  `ExportBuilder::create_internal` to pre-seed `EncryptedFile`'s derived keys and set
  `FEATURE_ENCRYPTED_PAGES` before the first page flush. If an identity is already cached,
  `EncryptedFile` verifies `(db_uuid, page_size)` match and otherwise fails with
  `EncryptedPageError::IdentityMismatch`.
- **Encrypted compaction and export**: `ExportBuilder::create_internal` checks
  `vfs.is_encrypted()`, sets `FEATURE_ENCRYPTED_PAGES` on the builder superblock, and calls
  `file.set_crypto_identity(sb.db_uuid, sb.page_size)` before any data page is written. Both
  `Container::compact()` and standalone `ExportBuilder` exports preserve `FEATURE_ENCRYPTED_PAGES`,
  encrypt all output pages with zero plaintext leakage, and reject missing or wrong keys on reopen.
- **Fail-closed recovery gate**: `recovery::recover` checks `FEATURE_ENCRYPTED_PAGES` against
  `vfs.is_encrypted()` immediately after `choose_slot` and before `file.len()` or `file.set_len()`.
  Opening an encrypted database without an encryption key fails closed with SQLSTATE `XX001`
  (leaving raw file bytes, including trailing MAC bytes, completely untouched). Opening an
  unencrypted database with an encryption key also fails closed with SQLSTATE `XX001`.
- **Embedded `Database` & CLI integration**:
  - `pgarbor` re-exports `EncryptionKey` and adds `OpenOptions::encryption_key: Option<EncryptionKey>`
    (default `None`); `OpenOptions::to_engine_options` wraps the base `Vfs` (`self.vfs` or `OsVfs`
    on non-wasm targets) in `EncryptedVfs`.
  - `pgarbor-cli` adds global `--key-env <VAR>` and `--key-file <FILE>` flags (mutually exclusive)
    supporting 32 raw bytes (file only), 64 hex chars (optional `hex:` prefix), or
    `passphrase:<text>` (derived via PBKDF2-HMAC-SHA256 with default iterations and salt
    `pgarbor-at-rest-v1`). `pgarbor init --encrypt` requires one of these flags and creates an
    encrypted database; all commands opening via `open_database` or `open_container_readonly`
    automatically apply the active key through a thread-local RAII guard.

## 5. Security considerations

- Committed PGArbor pages are strictly copy-on-write and written once per `page_id`, so committed
  pages never reuse a `(db_uuid, page_id)` nonce. If an uncommitted private page is spilled and
  overwritten in place multiple times within a single `WriteTxn` before commit, it would share the
  deterministic `(db_uuid, page_id)` nonce; a future format revision may add a per-write nonce if
  repeated private spills require IND-CPA protection between intermediate uncommitted disk states.
- Dual superblock slots remain plaintext (magic, version, feature flags, `page_size`, `db_uuid`,
  `commit_seq`, `directory_root`, `page_count`, `freelist_root`, `created_unix_ms`, CRC32C) so
  recovery and older-binary feature gating work without the key. Table data, schemas, indexes, keys,
  and overflow values reside exclusively in encrypted pages.
