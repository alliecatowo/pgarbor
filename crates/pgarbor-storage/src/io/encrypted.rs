//! Per-page authenticated encryption at rest (`FEATURE_ENCRYPTED_PAGES`, amendment
//! `storage-encryption-at-rest`).
//!
//! Pure constant-time cryptographic primitives built solely on `pgarbor-storage`'s existing `sha2`
//! dependency (zero new crate dependencies):
//! - RFC 8439 ChaCha20 block & stream cipher
//! - RFC 2104 / RFC 4231 HMAC-SHA256 + branchless constant-time comparison ([`ct_eq`])
//! - PBKDF2-HMAC-SHA256 (RFC 2898 / RFC 6070 PRF construction; RFC 7914 §11 vectors)
//! - Domain-separated `enc_key` and `mac_key` derived from `(master_key, db_uuid)` via SHA-256
//! - Per-write fresh CSPRNG nonce Encrypt-then-MAC (`nonce || ciphertext || tag`, 12-byte nonce
//!   prepended and 32-byte HMAC-SHA256 tag appended)
//!
//! Offset mapping in [`EncryptedVfs`]:
//! - Superblock slots `[0, 8192)` remain unencrypted for crash recovery and feature gating. When
//!   a valid superblock slot is written through `EncryptedVfs`, `FEATURE_ENCRYPTED_PAGES` is set
//!   and the CRC32C trailer is resealed.
//! - Data pages at logical offset `>= 8192` map bijectively:
//!   `logical_offset = 8192 + idx * page_size` <->
//!   `physical_offset = 8192 + idx * (page_size + PAGE_BLOCK_OVERHEAD)`.

use super::file_io::{FileIo, LockMode};
use super::vfs::{OpenMode, Vfs};
use crate::format::consts::{
    FEATURE_ENCRYPTED_PAGES, PAGES_OFFSET, SUPERBLOCK_SLOT_SIZE, is_valid_page_size, slot_offset,
};
use crate::format::superblock::{SlotStatus, Superblock, choose_slot, fill_os_random};
use pgarbor_common::DatabaseUuid;
use sha2::{Digest, Sha256};
use std::fmt;
use std::hint::black_box;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, compiler_fence};
use std::sync::{Arc, RwLock};

/// Length in bytes of a master key, derived subkey, and SHA-256 digest.
pub const ENCRYPTION_KEY_LEN: usize = 32;
/// Length in bytes of an RFC 8439 ChaCha20 nonce.
pub const PAGE_NONCE_LEN: usize = 12;
/// Length in bytes of the per-page HMAC-SHA256 authentication tag appended to each page block.
pub const PAGE_MAC_LEN: usize = 32;
/// Total per-page physical overhead (`PAGE_NONCE_LEN + PAGE_MAC_LEN`).
pub const PAGE_BLOCK_OVERHEAD: usize = PAGE_NONCE_LEN + PAGE_MAC_LEN;
/// Default PBKDF2-HMAC-SHA256 iteration count for passphrase-derived keys.
pub const DEFAULT_PBKDF2_ITERATIONS: u32 = 100_000;

const SHA256_BLOCK_LEN: usize = 64;
const CHACHA20_BLOCK_LEN: usize = 64;
const CHACHA20_INITIAL_COUNTER: u32 = 1;
const ENC_KEY_DOMAIN: &[u8] = b"PGARBOR-ENC-V1\0";
const MAC_KEY_DOMAIN: &[u8] = b"PGARBOR-MAC-V1\0";
const NONCE_DOMAIN: &[u8] = b"PGARBOR-NONCE-V1\0";
const TAG_DOMAIN: &[u8] = b"PGARBOR-TAG-V2\0";

/// Errors produced by encryption primitives or [`EncryptedVfs`] validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncryptedPageError {
    InvalidParameters(&'static str),
    UnalignedAccess { offset: u64, len: usize, page_size: u32 },
    MissingSuperblock,
    MissingFeatureFlag,
    IdentityMismatch,
    TruncatedPage { page_id: u64, expected: usize, actual: usize },
    AuthenticationFailed { page_id: u64 },
    InvalidSuperblock(String),
    OffsetOverflow,
    RngFailed(String),
}

impl fmt::Display for EncryptedPageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncryptedPageError::InvalidParameters(msg) => write!(f, "invalid encryption parameters: {msg}"),
            EncryptedPageError::UnalignedAccess { offset, len, page_size } => write!(
                f,
                "unaligned encrypted page access at offset {offset} (len {len}, page size {page_size})"
            ),
            EncryptedPageError::MissingSuperblock => {
                write!(f, "encrypted page accessed before a valid superblock was written")
            }
            EncryptedPageError::MissingFeatureFlag => {
                write!(f, "encrypted file superblock is missing FEATURE_ENCRYPTED_PAGES")
            }
            EncryptedPageError::IdentityMismatch => {
                write!(f, "superblock db_uuid or page_size changed on encrypted file")
            }
            EncryptedPageError::TruncatedPage { page_id, expected, actual } => write!(
                f,
                "truncated encrypted page {page_id}: expected {expected} bytes, got {actual}"
            ),
            EncryptedPageError::AuthenticationFailed { page_id } => {
                write!(f, "encrypted page {page_id} failed authentication")
            }
            EncryptedPageError::InvalidSuperblock(msg) => {
                write!(f, "invalid superblock in encrypted file: {msg}")
            }
            EncryptedPageError::OffsetOverflow => write!(f, "encrypted file offset overflow"),
            EncryptedPageError::RngFailed(msg) => write!(f, "failed to generate cryptographic nonce: {msg}"),
        }
    }
}

impl std::error::Error for EncryptedPageError {}

impl From<EncryptedPageError> for io::Error {
    fn from(err: EncryptedPageError) -> Self {
        let kind = match err {
            EncryptedPageError::InvalidParameters(_)
            | EncryptedPageError::UnalignedAccess { .. }
            | EncryptedPageError::OffsetOverflow => io::ErrorKind::InvalidInput,
            EncryptedPageError::MissingSuperblock
            | EncryptedPageError::MissingFeatureFlag
            | EncryptedPageError::IdentityMismatch
            | EncryptedPageError::TruncatedPage { .. }
            | EncryptedPageError::AuthenticationFailed { .. }
            | EncryptedPageError::InvalidSuperblock(_) => io::ErrorKind::InvalidData,
            EncryptedPageError::RngFailed(_) => io::ErrorKind::Other,
        };
        io::Error::new(kind, err)
    }
}

/// Zeroize `bytes` with volatile byte writes and a `SeqCst` compiler fence so dead-store
/// elimination cannot remove scrubbing.
pub(crate) fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, exclusively borrowed, aligned pointer to one `u8`.
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Internal zeroizing wrapper for fixed 32-byte key material.
#[derive(Clone)]
struct KeyMaterial([u8; ENCRYPTION_KEY_LEN]);

impl KeyMaterial {
    fn as_bytes(&self) -> &[u8; ENCRYPTION_KEY_LEN] {
        &self.0
    }
}

impl fmt::Debug for KeyMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for KeyMaterial {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Zeroizing 64-byte stack buffer for HMAC key padding and ChaCha20 keystream blocks.
struct SecretBlock([u8; SHA256_BLOCK_LEN]);

impl Drop for SecretBlock {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// 256-bit master encryption key.
///
/// `Debug` never prints key bytes, and `Drop` zeroizes the key buffer using volatile writes and a
/// `SeqCst` compiler fence.
#[derive(Clone)]
pub struct EncryptionKey([u8; ENCRYPTION_KEY_LEN]);

impl EncryptionKey {
    /// Construct a key from raw 32-byte master key material.
    pub fn from_raw(bytes: [u8; ENCRYPTION_KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Derive a 32-byte master key using PBKDF2-HMAC-SHA256 with the caller-supplied iteration
    /// count (`iterations` must be `>= 1`).
    pub fn from_passphrase(
        passphrase: &[u8],
        salt: &[u8],
        iterations: u32,
    ) -> Result<Self, EncryptedPageError> {
        let mut out = KeyMaterial([0u8; ENCRYPTION_KEY_LEN]);
        pbkdf2_hmac_sha256(passphrase, salt, iterations, &mut out.0)?;
        Ok(Self(out.0))
    }

    /// Derive a 32-byte master key using PBKDF2-HMAC-SHA256 with [`DEFAULT_PBKDF2_ITERATIONS`].
    pub fn from_passphrase_default(
        passphrase: &[u8],
        salt: &[u8],
    ) -> Result<Self, EncryptedPageError> {
        Self::from_passphrase(passphrase, salt, DEFAULT_PBKDF2_ITERATIONS)
    }

    /// Borrow the raw key bytes for cryptographic derivation.
    pub fn as_bytes(&self) -> &[u8; ENCRYPTION_KEY_LEN] {
        &self.0
    }
}

impl fmt::Debug for EncryptionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EncryptionKey([REDACTED])")
    }
}

impl Drop for EncryptionKey {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Branchless constant-time byte-slice comparison (returns `false` immediately if lengths differ).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    black_box(diff) == 0
}

#[inline]
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(16);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(12);

    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(8);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(7);
}

#[inline]
fn read_u32_le_4(src: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([src[off], src[off + 1], src[off + 2], src[off + 3]])
}

/// RFC 8439 §2.3 ChaCha20 block function producing 64 keystream bytes.
pub fn chacha20_block(
    key: &[u8; ENCRYPTION_KEY_LEN],
    counter: u32,
    nonce: &[u8; PAGE_NONCE_LEN],
) -> [u8; CHACHA20_BLOCK_LEN] {
    let initial: [u32; 16] = [
        0x6170_7865,
        0x3320_646e,
        0x7962_2d32,
        0x6b20_6574,
        read_u32_le_4(key, 0),
        read_u32_le_4(key, 4),
        read_u32_le_4(key, 8),
        read_u32_le_4(key, 12),
        read_u32_le_4(key, 16),
        read_u32_le_4(key, 20),
        read_u32_le_4(key, 24),
        read_u32_le_4(key, 28),
        counter,
        read_u32_le_4(nonce, 0),
        read_u32_le_4(nonce, 4),
        read_u32_le_4(nonce, 8),
    ];
    let mut working = initial;
    for _ in 0..10 {
        quarter_round(&mut working, 0, 4, 8, 12);
        quarter_round(&mut working, 1, 5, 9, 13);
        quarter_round(&mut working, 2, 6, 10, 14);
        quarter_round(&mut working, 3, 7, 11, 15);
        quarter_round(&mut working, 0, 5, 10, 15);
        quarter_round(&mut working, 1, 6, 11, 12);
        quarter_round(&mut working, 2, 7, 8, 13);
        quarter_round(&mut working, 3, 4, 9, 14);
    }
    let mut out = [0u8; CHACHA20_BLOCK_LEN];
    for (i, (&w, &init)) in working.iter().zip(initial.iter()).enumerate() {
        let word = w.wrapping_add(init).to_le_bytes();
        out[i * 4..i * 4 + 4].copy_from_slice(&word);
    }
    out
}

/// RFC 8439 §2.4 ChaCha20 stream XOR in place.
///
/// Fails with [`EncryptedPageError::InvalidParameters`] if the 32-bit block counter would wrap.
pub fn chacha20_xor(
    key: &[u8; ENCRYPTION_KEY_LEN],
    initial_counter: u32,
    nonce: &[u8; PAGE_NONCE_LEN],
    data: &mut [u8],
) -> Result<(), EncryptedPageError> {
    let mut counter = initial_counter;
    let mut keystream = SecretBlock([0u8; CHACHA20_BLOCK_LEN]);
    let mut chunks = data.chunks_mut(CHACHA20_BLOCK_LEN).peekable();
    while let Some(chunk) = chunks.next() {
        keystream.0 = chacha20_block(key, counter, nonce);
        for (dst, &ks) in chunk.iter_mut().zip(keystream.0.iter()) {
            *dst ^= ks;
        }
        if chunks.peek().is_some() {
            counter = counter
                .checked_add(1)
                .ok_or(EncryptedPageError::InvalidParameters("ChaCha20 block counter overflow"))?;
        }
    }
    Ok(())
}

/// RFC 2104 / RFC 4231 HMAC-SHA256 over a sequence of slices.
fn hmac_sha256_parts(key: &[u8], parts: &[&[u8]]) -> [u8; ENCRYPTION_KEY_LEN] {
    let mut k_pad = SecretBlock([0u8; SHA256_BLOCK_LEN]);
    if key.len() > SHA256_BLOCK_LEN {
        let digest = Sha256::digest(key);
        k_pad.0[..ENCRYPTION_KEY_LEN].copy_from_slice(&digest);
    } else {
        k_pad.0[..key.len()].copy_from_slice(key);
    }

    let mut ipad = SecretBlock([0x36u8; SHA256_BLOCK_LEN]);
    let mut opad = SecretBlock([0x5cu8; SHA256_BLOCK_LEN]);
    for i in 0..SHA256_BLOCK_LEN {
        ipad.0[i] ^= k_pad.0[i];
        opad.0[i] ^= k_pad.0[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad.0);
    for part in parts {
        inner.update(part);
    }
    let mut inner_digest: [u8; ENCRYPTION_KEY_LEN] = inner.finalize().into();

    let mut outer = Sha256::new();
    outer.update(opad.0);
    outer.update(inner_digest);
    let out: [u8; ENCRYPTION_KEY_LEN] = outer.finalize().into();
    zeroize_bytes(&mut inner_digest);
    out
}

/// RFC 2104 / RFC 4231 HMAC-SHA256.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; ENCRYPTION_KEY_LEN] {
    hmac_sha256_parts(key, &[msg])
}

/// PBKDF2-HMAC-SHA256 (RFC 2898 §5.2).
///
/// Rejects `iterations == 0` or an empty `out` buffer with
/// [`EncryptedPageError::InvalidParameters`].
pub fn pbkdf2_hmac_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out: &mut [u8],
) -> Result<(), EncryptedPageError> {
    if iterations == 0 {
        return Err(EncryptedPageError::InvalidParameters("PBKDF2 iterations must be >= 1"));
    }
    if out.is_empty() {
        return Err(EncryptedPageError::InvalidParameters("PBKDF2 output length must be >= 1"));
    }

    // Precompute ipad/opad once for the password across all iterations.
    let mut k_pad = SecretBlock([0u8; SHA256_BLOCK_LEN]);
    if password.len() > SHA256_BLOCK_LEN {
        let digest = Sha256::digest(password);
        k_pad.0[..ENCRYPTION_KEY_LEN].copy_from_slice(&digest);
    } else {
        k_pad.0[..password.len()].copy_from_slice(password);
    }
    let mut ipad = SecretBlock([0x36u8; SHA256_BLOCK_LEN]);
    let mut opad = SecretBlock([0x5cu8; SHA256_BLOCK_LEN]);
    for i in 0..SHA256_BLOCK_LEN {
        ipad.0[i] ^= k_pad.0[i];
        opad.0[i] ^= k_pad.0[i];
    }

    let mut base_inner = Sha256::new();
    base_inner.update(ipad.0);
    let mut base_outer = Sha256::new();
    base_outer.update(opad.0);

    let mut first = KeyMaterial([0u8; ENCRYPTION_KEY_LEN]);
    let mut mid = KeyMaterial([0u8; ENCRYPTION_KEY_LEN]);
    let mut u = KeyMaterial([0u8; ENCRYPTION_KEY_LEN]);
    let mut t = KeyMaterial([0u8; ENCRYPTION_KEY_LEN]);
    for (block_idx, chunk) in out.chunks_mut(ENCRYPTION_KEY_LEN).enumerate() {
        let block_num = u32::try_from(block_idx + 1)
            .map_err(|_| EncryptedPageError::InvalidParameters("PBKDF2 output too large"))?;
        let mut inner = base_inner.clone();
        inner.update(salt);
        inner.update(block_num.to_be_bytes());
        first.0 = inner.finalize().into();

        let mut outer = base_outer.clone();
        outer.update(first.0);
        u.0 = outer.finalize().into();
        t.0 = u.0;

        for _ in 1..iterations {
            let mut inner = base_inner.clone();
            inner.update(u.0);
            mid.0 = inner.finalize().into();
            let mut outer = base_outer.clone();
            outer.update(mid.0);
            u.0 = outer.finalize().into();
            for (acc, &next) in t.0.iter_mut().zip(u.0.iter()) {
                *acc ^= next;
            }
        }
        chunk.copy_from_slice(&t.0[..chunk.len()]);
    }
    // Overwrite cloned HMAC base hashers' internal state before returning.
    base_inner.reset();
    base_outer.reset();
    compiler_fence(Ordering::SeqCst);
    Ok(())
}

/// Derive domain-separated `(enc_key, mac_key)` from `(master_key, db_uuid)` via SHA-256.
pub fn derive_file_keys(
    master_key: &EncryptionKey,
    db_uuid: DatabaseUuid,
) -> ([u8; ENCRYPTION_KEY_LEN], [u8; ENCRYPTION_KEY_LEN]) {
    let mut enc_hasher = Sha256::new();
    enc_hasher.update(ENC_KEY_DOMAIN);
    enc_hasher.update(master_key.as_bytes());
    enc_hasher.update(db_uuid.0);
    let enc_key: [u8; ENCRYPTION_KEY_LEN] = enc_hasher.finalize().into();

    let mut mac_hasher = Sha256::new();
    mac_hasher.update(MAC_KEY_DOMAIN);
    mac_hasher.update(master_key.as_bytes());
    mac_hasher.update(db_uuid.0);
    let mac_key: [u8; ENCRYPTION_KEY_LEN] = mac_hasher.finalize().into();

    (enc_key, mac_key)
}

fn derive_file_key_material(master_key: &EncryptionKey, db_uuid: DatabaseUuid) -> (KeyMaterial, KeyMaterial) {
    let (mut enc, mut mac) = derive_file_keys(master_key, db_uuid);
    let out = (KeyMaterial(enc), KeyMaterial(mac));
    zeroize_bytes(&mut enc); zeroize_bytes(&mut mac); out
}
/// Derive domain-separated subkeys as `EncryptionKey`s, zeroizing temporaries via `write_volatile`.
pub(crate) fn derive_file_keys_zeroizing(master_key: &EncryptionKey, db_uuid: DatabaseUuid) -> (EncryptionKey, EncryptionKey) {
    let (enc, mac) = derive_file_key_material(master_key, db_uuid);
    (EncryptionKey(*enc.as_bytes()), EncryptionKey(*mac.as_bytes()))
}

/// Generate a fresh CSPRNG 12-byte RFC 8439 ChaCha20 nonce for each physical page write.
fn random_page_nonce() -> Result<[u8; PAGE_NONCE_LEN], EncryptedPageError> {
    let mut nonce = [0u8; PAGE_NONCE_LEN];
    fill_os_random(&mut nonce).map_err(|e| EncryptedPageError::RngFailed(e.to_string()))?;
    Ok(nonce)
}

/// Legacy deterministic nonce derivation for `(db_uuid, page_id)`.
#[deprecated(
    note = "deterministic nonces cause ChaCha20 nonce reuse across rewrites, spills, and compactions; encrypt_page_block uses a fresh CSPRNG nonce per write"
)]
pub fn derive_page_nonce(db_uuid: DatabaseUuid, page_id: u64) -> [u8; PAGE_NONCE_LEN] {
    let mut h = Sha256::new();
    h.update(NONCE_DOMAIN);
    h.update(db_uuid.0);
    h.update(page_id.to_le_bytes());
    let digest = h.finalize();
    let mut nonce = [0u8; PAGE_NONCE_LEN];
    nonce.copy_from_slice(&digest[..PAGE_NONCE_LEN]);
    nonce
}

fn compute_page_tag(
    mac_key: &[u8; ENCRYPTION_KEY_LEN],
    db_uuid: DatabaseUuid,
    page_id: u64,
    nonce: &[u8; PAGE_NONCE_LEN],
    ciphertext: &[u8],
) -> [u8; PAGE_MAC_LEN] {
    let page_le = page_id.to_le_bytes();
    hmac_sha256_parts(mac_key, &[TAG_DOMAIN, &db_uuid.0, &page_le, nonce, ciphertext])
}

/// Encrypt a single plaintext page using a fresh CSPRNG nonce and write
/// `nonce || ciphertext || tag` into `out` (`out.len()` must equal
/// `plaintext.len() + PAGE_BLOCK_OVERHEAD`).
pub fn encrypt_page_block(
    enc_key: &[u8; ENCRYPTION_KEY_LEN],
    mac_key: &[u8; ENCRYPTION_KEY_LEN],
    db_uuid: DatabaseUuid,
    page_id: u64,
    plaintext: &[u8],
    out: &mut [u8],
) -> Result<(), EncryptedPageError> {
    let expected = plaintext
        .len()
        .checked_add(PAGE_BLOCK_OVERHEAD)
        .ok_or(EncryptedPageError::OffsetOverflow)?;
    if out.len() != expected {
        return Err(EncryptedPageError::InvalidParameters("output block size mismatch"));
    }
    let nonce = random_page_nonce()?;
    let (nonce_slot, rest) = out.split_at_mut(PAGE_NONCE_LEN);
    let (ciphertext, tag_slot) = rest.split_at_mut(plaintext.len());
    nonce_slot.copy_from_slice(&nonce);
    ciphertext.copy_from_slice(plaintext);
    chacha20_xor(enc_key, CHACHA20_INITIAL_COUNTER, &nonce, ciphertext)?;
    let tag = compute_page_tag(mac_key, db_uuid, page_id, &nonce, ciphertext);
    tag_slot.copy_from_slice(&tag);
    Ok(())
}

/// Verify the 32-byte HMAC-SHA256 tag (covering `db_uuid`, `page_id`, `nonce`, and `ciphertext`)
/// in constant time before decrypting `block` into `out` (`block.len()` must equal
/// `out.len() + PAGE_BLOCK_OVERHEAD`). On failure, `out` is zeroized.
pub fn decrypt_page_block(
    enc_key: &[u8; ENCRYPTION_KEY_LEN],
    mac_key: &[u8; ENCRYPTION_KEY_LEN],
    db_uuid: DatabaseUuid,
    page_id: u64,
    block: &[u8],
    out: &mut [u8],
) -> Result<(), EncryptedPageError> {
    let expected = out
        .len()
        .checked_add(PAGE_BLOCK_OVERHEAD)
        .ok_or(EncryptedPageError::OffsetOverflow)?;
    if block.len() != expected {
        zeroize_bytes(out);
        return Err(EncryptedPageError::TruncatedPage {
            page_id,
            expected,
            actual: block.len(),
        });
    }
    let (nonce_slice, rest) = block.split_at(PAGE_NONCE_LEN);
    let mut nonce = [0u8; PAGE_NONCE_LEN];
    nonce.copy_from_slice(nonce_slice);
    let (ciphertext, stored_tag) = rest.split_at(out.len());
    let expected_tag = compute_page_tag(mac_key, db_uuid, page_id, &nonce, ciphertext);
    if !ct_eq(stored_tag, &expected_tag) {
        zeroize_bytes(out);
        return Err(EncryptedPageError::AuthenticationFailed { page_id });
    }
    out.copy_from_slice(ciphertext);
    if let Err(err) = chacha20_xor(enc_key, CHACHA20_INITIAL_COUNTER, &nonce, out) {
        zeroize_bytes(out);
        return Err(err);
    }
    Ok(())
}

/// Physical byte length of one encrypted page block (`page_size + PAGE_BLOCK_OVERHEAD`).
#[inline]
fn physical_page_size(page_size: u32) -> Result<u64, EncryptedPageError> {
    u64::from(page_size)
        .checked_add(PAGE_BLOCK_OVERHEAD as u64)
        .ok_or(EncryptedPageError::OffsetOverflow)
}

/// Convert an exact page-aligned logical file length to its physical length.
pub fn logical_to_physical_len(logical_len: u64, page_size: u32) -> Result<u64, EncryptedPageError> {
    if !is_valid_page_size(page_size) {
        return Err(EncryptedPageError::InvalidParameters("invalid page size"));
    }
    if logical_len <= PAGES_OFFSET {
        return Ok(logical_len);
    }
    let tail = logical_len - PAGES_OFFSET;
    let ps = u64::from(page_size);
    if !tail.is_multiple_of(ps) {
        return Err(EncryptedPageError::UnalignedAccess {
            offset: logical_len,
            len: 0,
            page_size,
        });
    }
    let pages = tail / ps;
    let phys_ps = physical_page_size(page_size)?;
    pages
        .checked_mul(phys_ps)
        .and_then(|n| PAGES_OFFSET.checked_add(n))
        .ok_or(EncryptedPageError::OffsetOverflow)
}

/// Convert a physical file length to its logical file length.
///
/// Partial trailing blocks (`0 < rem < page_size + PAGE_BLOCK_OVERHEAD`) clamp to
/// `rem.min(page_size - 1)` so a truncated nonce/MAC block remains strictly shorter than
/// `committed_len` while an uncommitted tail beyond `committed_len` stays visible for recovery
/// truncation.
pub fn physical_to_logical_len(physical_len: u64, page_size: u32) -> Result<u64, EncryptedPageError> {
    if !is_valid_page_size(page_size) {
        return Err(EncryptedPageError::InvalidParameters("invalid page size"));
    }
    if physical_len <= PAGES_OFFSET {
        return Ok(physical_len);
    }
    let tail = physical_len - PAGES_OFFSET;
    let ps = u64::from(page_size);
    let phys_ps = physical_page_size(page_size)?;
    let full_pages = tail / phys_ps;
    let rem = tail % phys_ps;
    let partial = if rem == 0 {
        0
    } else {
        rem.min(ps.saturating_sub(1))
    };
    full_pages
        .checked_mul(ps)
        .and_then(|n| n.checked_add(partial))
        .and_then(|n| PAGES_OFFSET.checked_add(n))
        .ok_or(EncryptedPageError::OffsetOverflow)
}

#[path = "encrypted_fs.rs"]
mod encrypted_fs;

pub use encrypted_fs::{EncryptedFile, EncryptedVfs};

#[cfg(test)]
#[path = "encrypted_tests.rs"]
mod tests;
