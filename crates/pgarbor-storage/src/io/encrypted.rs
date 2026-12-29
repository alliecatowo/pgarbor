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

#[derive(Clone, Debug)]
struct DerivedFileState {
    db_uuid: DatabaseUuid,
    page_size: u32,
    enc_key: KeyMaterial,
    mac_key: KeyMaterial,
}

impl DerivedFileState {
    fn derive(master_key: &EncryptionKey, db_uuid: DatabaseUuid, page_size: u32) -> Self {
        let (enc_key, mac_key) = derive_file_key_material(master_key, db_uuid);
        Self { db_uuid, page_size, enc_key, mac_key }
    }
}

fn read_fill_exact_or_eof(file: &dyn FileIo, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut done = 0usize;
    while done < buf.len() {
        match file.read_at(offset + done as u64, &mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

fn stamp_encrypted_feature(slot: &mut [u8]) {
    let flags = u64::from_le_bytes([
        slot[16], slot[17], slot[18], slot[19], slot[20], slot[21], slot[22], slot[23],
    ]);
    if (flags & FEATURE_ENCRYPTED_PAGES) == 0 {
        let updated = flags | FEATURE_ENCRYPTED_PAGES;
        slot[16..24].copy_from_slice(&updated.to_le_bytes());
        let crc = crc32c::crc32c(&slot[0..88]);
        slot[88..92].copy_from_slice(&crc.to_le_bytes());
    }
}

fn meta_lock_err() -> io::Error {
    io::Error::other("EncryptedFile metadata lock poisoned")
}

/// Encrypted [`FileIo`] handle opened through [`EncryptedVfs`].
pub struct EncryptedFile {
    inner: Box<dyn FileIo>,
    key: Arc<EncryptionKey>,
    meta: RwLock<Option<DerivedFileState>>,
}

impl fmt::Debug for EncryptedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached = self.meta.read().ok().and_then(|g| g.as_ref().map(|m| (m.db_uuid, m.page_size)));
        f.debug_struct("EncryptedFile")
            .field("inner", &self.inner)
            .field("meta", &cached)
            .finish()
    }
}

impl EncryptedFile {
    fn new(inner: Box<dyn FileIo>, key: Arc<EncryptionKey>) -> Self {
        Self { inner, key, meta: RwLock::new(None) }
    }

    fn load_meta_from_inner(&self, require_flag: bool) -> io::Result<DerivedFileState> {
        let mut slots = [SlotStatus::Empty, SlotStatus::Empty];
        for (i, slot) in slots.iter_mut().enumerate() {
            let mut buf = vec![0u8; SUPERBLOCK_SLOT_SIZE];
            let _ = read_fill_exact_or_eof(self.inner.as_ref(), slot_offset(i), &mut buf)?;
            *slot = Superblock::decode(&buf)
                .map_err(|e| io::Error::from(EncryptedPageError::InvalidSuperblock(e.message.clone())))?;
        }
        let choice = choose_slot(Path::new("<encrypted>"), &slots)
            .map_err(|e| io::Error::from(EncryptedPageError::InvalidSuperblock(e.message.clone())))?;
        let sb = choice.superblock;
        if require_flag && (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) == 0 {
            return Err(EncryptedPageError::MissingFeatureFlag.into());
        }
        Ok(DerivedFileState::derive(&self.key, sb.db_uuid, sb.page_size))
    }

    fn ensure_meta(&self, require_flag: bool) -> io::Result<DerivedFileState> {
        if let Some(m) = self.meta.read().map_err(|_| meta_lock_err())?.clone() {
            return Ok(m);
        }
        let loaded = self.load_meta_from_inner(require_flag)?;
        let mut guard = self.meta.write().map_err(|_| meta_lock_err())?;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        *guard = Some(loaded.clone());
        Ok(loaded)
    }

    fn write_superblock_region(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let slot_size = SUPERBLOCK_SLOT_SIZE as u64;
        let is_slot_aligned = offset.is_multiple_of(slot_size)
            && (buf.len() as u64).is_multiple_of(slot_size)
            && end <= PAGES_OFFSET;
        if !is_slot_aligned {
            return Err(EncryptedPageError::UnalignedAccess { offset, len: buf.len(), page_size: SUPERBLOCK_SLOT_SIZE as u32 }.into());
        }

        let mut patched = buf.to_vec();
        let mut discovered: Option<(DatabaseUuid, u32)> = None;
        for s in 0..(patched.len() / SUPERBLOCK_SLOT_SIZE) {
            let start = s * SUPERBLOCK_SLOT_SIZE;
            let slot_slice = &mut patched[start..start + SUPERBLOCK_SLOT_SIZE];
            if let Ok(SlotStatus::Valid(sb)) = Superblock::decode(slot_slice) {
                if let Some((prev_uuid, prev_ps)) = discovered
                    && (prev_uuid != sb.db_uuid || prev_ps != sb.page_size)
                {
                    return Err(EncryptedPageError::IdentityMismatch.into());
                }
                discovered = Some((sb.db_uuid, sb.page_size));
                stamp_encrypted_feature(slot_slice);
            }
        }

        if let Some((uuid, ps)) = discovered {
            let mut guard = self.meta.write().map_err(|_| meta_lock_err())?;
            if let Some(existing) = guard.as_ref() {
                if existing.db_uuid != uuid || existing.page_size != ps {
                    return Err(EncryptedPageError::IdentityMismatch.into());
                }
            } else {
                *guard = Some(DerivedFileState::derive(&self.key, uuid, ps));
            }
        }

        self.inner.write_all_at(offset, &patched)?;
        Ok(buf.len())
    }

    fn read_data_region(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let _ = end;
        let physical_len = self.inner.len()?;
        if physical_len <= PAGES_OFFSET {
            return Ok(0);
        }
        let state = self.ensure_meta(true)?;
        let ps_u32 = state.page_size;
        let ps = ps_u32 as usize;
        let phys_ps = ps
            .checked_add(PAGE_BLOCK_OVERHEAD)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let phys_ps_u64 = phys_ps as u64;

        let mut phys_buf = vec![0u8; phys_ps];
        let mut plain_buf = vec![0u8; ps];
        let mut copied = 0usize;
        let mut logical_pos = offset;

        while copied < buf.len() {
            let rel = logical_pos - PAGES_OFFSET;
            let idx = rel / ps as u64;
            let in_page = (rel % ps as u64) as usize;
            let take = (ps - in_page).min(buf.len() - copied);
            let page_id = idx
                .checked_add(1)
                .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
            let phys_off = idx
                .checked_mul(phys_ps_u64)
                .and_then(|n| PAGES_OFFSET.checked_add(n))
                .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;

            let read = read_fill_exact_or_eof(self.inner.as_ref(), phys_off, &mut phys_buf)?;
            if read == 0 {
                break;
            }
            if read < phys_ps {
                zeroize_bytes(&mut plain_buf);
                return Err(EncryptedPageError::TruncatedPage {
                    page_id,
                    expected: phys_ps,
                    actual: read,
                }
                .into());
            }
            if let Err(err) = decrypt_page_block(
                state.enc_key.as_bytes(),
                state.mac_key.as_bytes(),
                state.db_uuid,
                page_id,
                &phys_buf,
                &mut plain_buf,
            ) {
                zeroize_bytes(&mut plain_buf);
                return Err(err.into());
            }
            buf[copied..copied + take].copy_from_slice(&plain_buf[in_page..in_page + take]);
            copied += take;
            logical_pos = logical_pos
                .checked_add(take as u64)
                .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        }
        zeroize_bytes(&mut plain_buf);
        Ok(copied)
    }

    fn write_data_region(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let state = self.ensure_meta(false)?;
        let ps_u32 = state.page_size;
        let ps = ps_u32 as usize;
        let phys_ps = ps
            .checked_add(PAGE_BLOCK_OVERHEAD)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let rel = offset - PAGES_OFFSET;
        if !rel.is_multiple_of(ps as u64) || !buf.len().is_multiple_of(ps) {
            return Err(EncryptedPageError::UnalignedAccess {
                offset,
                len: buf.len(),
                page_size: ps_u32,
            }
            .into());
        }

        let start_idx = rel / ps as u64;
        let page_count = buf.len() / ps;
        let phys_off = start_idx
            .checked_mul(phys_ps as u64)
            .and_then(|n| PAGES_OFFSET.checked_add(n))
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let total_phys = page_count
            .checked_mul(phys_ps)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let mut phys_buf = vec![0u8; total_phys];

        for i in 0..page_count {
            let page_id = start_idx
                .checked_add(i as u64)
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
            let src = &buf[i * ps..(i + 1) * ps];
            let dst = &mut phys_buf[i * phys_ps..(i + 1) * phys_ps];
            encrypt_page_block(
                state.enc_key.as_bytes(),
                state.mac_key.as_bytes(),
                state.db_uuid,
                page_id,
                src,
                dst,
            )?;
        }

        self.inner.write_all_at(phys_off, &phys_buf)?;
        Ok(buf.len())
    }
}

impl FileIo for EncryptedFile {
    fn identity(&self) -> io::Result<(u64, u64)> {
        self.inner.identity()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        if end <= PAGES_OFFSET {
            return self.inner.read_at(offset, buf);
        }
        if offset >= PAGES_OFFSET {
            return self.read_data_region(offset, buf);
        }
        let prefix_len = (PAGES_OFFSET - offset) as usize;
        let n = read_fill_exact_or_eof(self.inner.as_ref(), offset, &mut buf[..prefix_len])?;
        if n < prefix_len {
            return Ok(n);
        }
        let m = self.read_data_region(PAGES_OFFSET, &mut buf[prefix_len..])?;
        Ok(n + m)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        if end <= PAGES_OFFSET {
            return self.write_superblock_region(offset, buf);
        }
        if offset >= PAGES_OFFSET {
            return self.write_data_region(offset, buf);
        }
        let prefix_len = (PAGES_OFFSET - offset) as usize;
        // Resolve crypto identity from cached meta, from a valid superblock inside `buf[..prefix_len]`
        // (for brand-new files), or from disk, and validate data-region alignment BEFORE mutating.
        let cached = self.meta.read().map_err(|_| meta_lock_err())?.clone();
        let state = match cached {
            Some(m) => m,
            None => {
                let slot_size = SUPERBLOCK_SLOT_SIZE as u64;
                let mut from_buf: Option<(DatabaseUuid, u32)> = None;
                if offset.is_multiple_of(slot_size) && (prefix_len as u64).is_multiple_of(slot_size) {
                    for s in 0..(prefix_len / SUPERBLOCK_SLOT_SIZE) {
                        let start = s * SUPERBLOCK_SLOT_SIZE;
                        if let Ok(SlotStatus::Valid(sb)) =
                            Superblock::decode(&buf[start..start + SUPERBLOCK_SLOT_SIZE])
                        {
                            if let Some((prev_uuid, prev_ps)) = from_buf
                                && (prev_uuid != sb.db_uuid || prev_ps != sb.page_size)
                            {
                                return Err(EncryptedPageError::IdentityMismatch.into());
                            }
                            from_buf = Some((sb.db_uuid, sb.page_size));
                        }
                    }
                }
                match from_buf {
                    Some((uuid, ps)) => DerivedFileState::derive(&self.key, uuid, ps),
                    None => self.ensure_meta(false)?,
                }
            }
        };
        let suffix_len = buf.len() - prefix_len;
        if !suffix_len.is_multiple_of(state.page_size as usize) {
            return Err(EncryptedPageError::UnalignedAccess {
                offset: PAGES_OFFSET,
                len: suffix_len,
                page_size: state.page_size,
            }
            .into());
        }
        let written_prefix = self.write_superblock_region(offset, &buf[..prefix_len])?;
        if written_prefix < prefix_len {
            return Ok(written_prefix);
        }
        let written_suffix = self.write_data_region(PAGES_OFFSET, &buf[prefix_len..])?;
        Ok(written_prefix + written_suffix)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.inner.sync_data()
    }

    fn sync_barrier(&self) -> io::Result<()> {
        self.inner.sync_barrier()
    }

    fn sync_all(&self) -> io::Result<()> {
        self.inner.sync_all()
    }

    fn sync_with(&self, method: super::file_io::WalSyncMethod) -> io::Result<()> {
        self.inner.sync_with(method)
    }

    fn len(&self) -> io::Result<u64> {
        let physical_len = self.inner.len()?;
        if physical_len <= PAGES_OFFSET {
            return Ok(physical_len);
        }
        let state = self.ensure_meta(true)?;
        Ok(physical_to_logical_len(physical_len, state.page_size)?)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        if len <= PAGES_OFFSET {
            self.inner.set_len(len)?;
            if len == 0 {
                *self.meta.write().map_err(|_| meta_lock_err())? = None;
            }
            return Ok(());
        }
        let state = self.ensure_meta(false)?;
        let phys_len = logical_to_physical_len(len, state.page_size)?;
        self.inner.set_len(phys_len)
    }

    fn try_lock(&self, mode: LockMode) -> io::Result<()> {
        self.inner.try_lock(mode)
    }

    fn unlock(&self) -> io::Result<()> {
        self.inner.unlock()
    }

    fn set_crypto_identity(&self, db_uuid: DatabaseUuid, page_size: u32) -> io::Result<()> {
        if !is_valid_page_size(page_size) {
            return Err(EncryptedPageError::InvalidParameters("invalid page size").into());
        }
        let mut guard = self.meta.write().map_err(|_| meta_lock_err())?;
        if let Some(existing) = guard.as_ref() {
            if existing.db_uuid != db_uuid || existing.page_size != page_size {
                return Err(EncryptedPageError::IdentityMismatch.into());
            }
        } else {
            *guard = Some(DerivedFileState::derive(&self.key, db_uuid, page_size));
        }
        Ok(())
    }
}

/// [`Vfs`] wrapper that transparently encrypts and authenticates data pages at rest.
///
/// Dual superblock slots `[0, 8192)` remain unencrypted (carrying `FEATURE_ENCRYPTED_PAGES`) so
/// crash recovery and older-binary feature gating work without exposing data pages.
#[derive(Clone)]
pub struct EncryptedVfs<V: Vfs> {
    inner: V,
    key: Arc<EncryptionKey>,
}

impl<V: Vfs> EncryptedVfs<V> {
    /// Wrap `inner` using `key` as the 256-bit master encryption key.
    pub fn new(inner: V, key: EncryptionKey) -> Self {
        Self { inner, key: Arc::new(key) }
    }

    /// Borrow the underlying VFS (for tests and raw-byte inspection).
    pub fn inner(&self) -> &V {
        &self.inner
    }
}

impl<V: Vfs> fmt::Debug for EncryptedVfs<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncryptedVfs")
            .field("inner", &self.inner)
            .field("key", &self.key)
            .finish()
    }
}

impl<V: Vfs> Vfs for EncryptedVfs<V> {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        let file = self.inner.open(path, mode)?;
        Ok(Box::new(EncryptedFile::new(file, self.key.clone())))
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        self.inner.exists(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }

    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename_noreplace(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }

    fn host_path(&self, path: &Path) -> Option<PathBuf> {
        self.inner.host_path(path)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.inner.sync_dir(dir)
    }

    fn is_encrypted(&self) -> bool {
        true
    }

    fn supports_wal_sidecar(&self) -> bool {
        self.inner.supports_wal_sidecar()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{Container, CreateOptions, OpenOptions, SyncMode, VerifyLevel};
    use crate::io::MemVfs;
    use pgarbor_common::{CommitSeq, KvRead, PageId};

    fn from_hex(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        let mut out = Vec::with_capacity(clean.len() / 2);
        let bytes = clean.as_bytes();
        for pair in bytes.chunks_exact(2) {
            let hi = (pair[0] as char).to_digit(16).expect("hex") as u8;
            let lo = (pair[1] as char).to_digit(16).expect("hex") as u8;
            out.push((hi << 4) | lo);
        }
        out
    }

    #[test]
    fn rfc8439_chacha20_block_vector_2_3_2() {
        let key: [u8; 32] = from_hex(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        )
        .try_into()
        .expect("len");
        let nonce: [u8; 12] = from_hex("000000090000004a00000000").try_into().expect("len");
        let expected = from_hex(
            "10f1e7e4d13b5915500fdd1fa32071c4\
             c7d1f4c733c068030422aa9ac3d46c4e\
             d2826446079faa0914c2d705d98b02a2\
             b5129cd1de164eb9cbd083e8a2503c4e",
        );
        assert_eq!(chacha20_block(&key, 1, &nonce).as_slice(), expected.as_slice());
    }

    #[test]
    fn rfc8439_chacha20_cipher_vector_2_4_2() {
        let key: [u8; 32] = from_hex(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        )
        .try_into()
        .expect("len");
        let nonce: [u8; 12] = from_hex("000000000000004a00000000").try_into().expect("len");
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected = from_hex(
            "6e2e359a2568f98041ba0728dd0d6981\
             e97e7aec1d4360c20a27afccfd9fae0b\
             f91b65c5524733ab8f593dabcd62b357\
             1639d624e65152ab8f530c359f0861d8\
             07ca0dbf500d6a6156a38e088a22b65e\
             52bc514d16ccf806818ce91ab7793736\
             5af90bbf74a35be6b40b8eedf2785e42\
             874d",
        );
        let mut buf = plaintext.to_vec();
        chacha20_xor(&key, 1, &nonce, &mut buf).expect("encrypt");
        assert_eq!(buf, expected);
        chacha20_xor(&key, 1, &nonce, &mut buf).expect("decrypt");
        assert_eq!(buf.as_slice(), plaintext.as_slice());
    }

    #[test]
    fn rfc4231_hmac_sha256_vectors() {
        // Test Case 1
        assert_eq!(
            hmac_sha256(&[0x0b; 20], b"Hi There").as_slice(),
            from_hex("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7").as_slice()
        );
        // Test Case 2
        assert_eq!(
            hmac_sha256(b"Jefe", b"what do ya want for nothing?").as_slice(),
            from_hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843").as_slice()
        );
        // Test Case 3
        assert_eq!(
            hmac_sha256(&[0xaa; 20], &[0xdd; 50]).as_slice(),
            from_hex("773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe").as_slice()
        );
        // Test Case 6 (key > 64-byte block size)
        assert_eq!(
            hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )
            .as_slice(),
            from_hex("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54").as_slice()
        );
    }

    #[test]
    fn pbkdf2_hmac_sha256_known_answer_vectors() {
        type Vector<'a> = (&'a [u8], &'a [u8], u32, usize, &'a str);
        let cases: &[Vector<'_>] = &[
            (
                b"password",
                b"salt",
                1,
                32,
                "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
            ),
            (
                b"password",
                b"salt",
                2,
                32,
                "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
            ),
            (
                b"password",
                b"salt",
                4096,
                32,
                "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
            ),
            (
                b"passwordPASSWORDpassword",
                b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
                4096,
                40,
                "348c89dbcbd32b2f32d814b8116e84cf2b17347ebc1800181c4e2a1fb8dd53e1c635518c7dac47e9",
            ),
            (
                b"pass\0word",
                b"sa\0lt",
                4096,
                16,
                "89b69d0516f829893c696226650a8687",
            ),
            // RFC 7914 §11
            (
                b"Password",
                b"NaCl",
                80_000,
                64,
                "4ddcd8f60b98be21830cee5ef22701f9641a4418d04c0414aeff08876b34ab56\
                 a1d425a1225833549adb841b51c9b3176a272bdebba1d078478f62b397f33c8d",
            ),
        ];
        for &(pw, salt, iters, dklen, hex) in cases {
            let mut out = vec![0u8; dklen];
            pbkdf2_hmac_sha256(pw, salt, iters, &mut out).expect("pbkdf2");
            assert_eq!(out, from_hex(hex));
        }
        let mut tiny = [0u8; 32];
        assert_eq!(
            pbkdf2_hmac_sha256(b"pw", b"salt", 0, &mut tiny),
            Err(EncryptedPageError::InvalidParameters("PBKDF2 iterations must be >= 1"))
        );
        assert_eq!(
            pbkdf2_hmac_sha256(b"pw", b"salt", 1, &mut []),
            Err(EncryptedPageError::InvalidParameters("PBKDF2 output length must be >= 1"))
        );
    }

    #[test]
    fn key_debug_is_redacted_zeroize_and_ct_eq() {
        let raw = [0xA5u8; 32];
        let key = EncryptionKey::from_raw(raw);
        let dbg = format!("{key:?}");
        assert_eq!(dbg, "EncryptionKey([REDACTED])");
        assert!(!dbg.contains("a5") && !dbg.contains("165"));
        let vfs_dbg = format!("{:?}", EncryptedVfs::new(MemVfs::new(), key));
        assert!(vfs_dbg.contains("[REDACTED]"));
        assert!(!vfs_dbg.contains("a5") && !vfs_dbg.contains("165"));

        let mut buf = [0x5Au8; 32];
        zeroize_bytes(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));

        assert!(ct_eq(b"hello world", b"hello world"));
        assert!(!ct_eq(b"hello world", b"hello worlD"));
        assert!(!ct_eq(b"short", b"longer"));
    }

    #[test]
    fn container_roundtrip_no_plaintext_leak_and_feature_flag() {
        let mem = MemVfs::new();
        let key = EncryptionKey::from_passphrase(b"correct-horse-battery-staple", b"pgarbor-salt", 1024)
            .expect("derive");
        let vfs = Arc::new(EncryptedVfs::new(mem.clone(), key.clone()));
        let path = Path::new("/secret.pga");
        let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };

        let secret_key = b"TOP_SECRET_KEY_ALPHA_9f8e7d";
        let secret_val = b"CLASSIFIED_VALUE_BETA_0123456789_PAYLOAD";

        let c = Container::create_with(vfs.clone(), path, &copts).expect("create");
        let uuid = c.db_uuid();
        let mut w = c.begin_write().expect("begin");
        let dir = w.directory_root();
        let mut tree_root = PageId::NONE;
        for i in 0..40u32 {
            let k = format!("{}-{i:03}", std::str::from_utf8(secret_key).expect("utf8"));
            let v = format!("{}-{i:03}", std::str::from_utf8(secret_val).expect("utf8"));
            tree_root = w.put(tree_root, k.as_bytes(), v.as_bytes()).expect("put").root;
        }
        let new_dir = w.put(dir, b"Rmain", &tree_root.0.to_le_bytes()).expect("dir put").root;
        w.set_directory_root(new_dir);
        let committed_seq = w.commit().expect("commit");
        let page_count = c.superblock().page_count;
        assert!(page_count >= 2);
        c.close().expect("close");

        // Raw buffer checks: exact physical size, FEATURE_ENCRYPTED_PAGES set, ZERO plaintext leaks.
        let raw = mem.read_bytes(path).expect("raw bytes");
        assert_eq!(
            raw.len() as u64,
            PAGES_OFFSET + page_count * (4096 + PAGE_BLOCK_OVERHEAD as u64)
        );
        for needle in [secret_key.as_slice(), secret_val.as_slice(), b"PGAp"] {
            assert!(
                !raw.windows(needle.len()).any(|w| w == needle),
                "raw container leaked plaintext bytes"
            );
        }
        let slot0 = Superblock::decode(&raw[..SUPERBLOCK_SLOT_SIZE]).expect("decode0");
        let slot1 = Superblock::decode(&raw[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE]).expect("decode1");
        let sb0 = slot0.valid().expect("slot0 valid");
        let sb1 = slot1.valid().expect("slot1 valid");
        assert_ne!(sb0.feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
        assert_ne!(sb1.feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
        // Simulate logical/physical len bijective mapping and partial-tail clamping.
        assert_eq!(
            physical_to_logical_len(raw.len() as u64, 4096).expect("phys->log"),
            PAGES_OFFSET + page_count * 4096
        );
        assert_eq!(
            logical_to_physical_len(PAGES_OFFSET + page_count * 4096, 4096).expect("log->phys"),
            raw.len() as u64
        );
        assert_eq!(
            physical_to_logical_len(raw.len() as u64 - 1, 4096).expect("clamped"),
            PAGES_OFFSET + page_count * 4096 - 1
        );
        assert_eq!(
            physical_to_logical_len(raw.len() as u64 + 100, 4096).expect("tail"),
            PAGES_OFFSET + page_count * 4096 + 100
        );

        // Unencrypted read-only open fails closed on ciphertext page verification without modifying
        // the file (plain writable open would truncate the MAC tail before VerifyLevel runs).
        let unenc_ro = OpenOptions {
            read_only: true,
            verify: VerifyLevel::Roots,
            sync: SyncMode::Off,
            ..OpenOptions::default()
        };
        assert!(Container::open_with(Arc::new(mem.clone()), path, &unenc_ro).is_err());

        // Reopen through EncryptedVfs and read every key back intact.
        let oopts = OpenOptions { verify: VerifyLevel::Roots, sync: SyncMode::Off, ..OpenOptions::default() };
        let reopened = Container::open_with(vfs, path, &oopts).expect("reopen");
        assert_eq!(reopened.db_uuid(), uuid);
        assert_eq!(reopened.commit_seq(), committed_seq);
        assert_ne!(reopened.superblock().feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
        let snap = reopened.snapshot();
        let got_root = PageId(u64::from_le_bytes(
            snap.directory().get(b"Rmain").expect("dir get").expect("present").try_into().expect("u64"),
        ));
        let tree = snap.tree(got_root).expect("tree");
        for i in 0..40u32 {
            let k = format!("{}-{i:03}", std::str::from_utf8(secret_key).expect("utf8"));
            let v = format!("{}-{i:03}", std::str::from_utf8(secret_val).expect("utf8"));
            assert_eq!(tree.get(k.as_bytes()).expect("get"), Some(v.into_bytes()));
        }
        reopened.close().expect("close reopened");
    }

    #[test]
    fn wrong_key_ciphertext_flip_tag_flip_and_truncation_fail_closed() {
        let mem = MemVfs::new();
        let good_key = EncryptionKey::from_raw([0x11u8; 32]);
        let bad_key = EncryptionKey::from_raw([0x22u8; 32]);
        let path = Path::new("/auth.pga");
        let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
        let good_vfs = Arc::new(EncryptedVfs::new(mem.clone(), good_key));
        let c = Container::create_with(good_vfs.clone(), path, &copts).expect("create");
        let mut w = c.begin_write().expect("begin");
        let new_dir = w.put(w.directory_root(), b"k", b"v-secret").expect("put").root;
        w.set_directory_root(new_dir);
        w.commit().expect("commit");
        c.close().expect("close");
        let original = mem.read_bytes(path).expect("raw");
        let oopts = OpenOptions { verify: VerifyLevel::Roots, sync: SyncMode::Off, ..OpenOptions::default() };

        // Wrong key.
        let bad_vfs = Arc::new(EncryptedVfs::new(mem.clone(), bad_key));
        let err = Container::open_with(bad_vfs, path, &oopts).expect_err("wrong key must fail");
        assert!(err.message.contains("authentication") || err.detail.as_deref().unwrap_or("").contains("authentication"));

        // 1-bit flip in nonce (first byte of page 1).
        let mut flipped_nonce = original.clone();
        flipped_nonce[PAGES_OFFSET as usize] ^= 0x01;
        mem.write_bytes(path, flipped_nonce);
        assert!(Container::open_with(good_vfs.clone(), path, &oopts).is_err());

        // 1-bit flip in ciphertext (first byte after nonce in page 1).
        let mut flipped_ct = original.clone();
        flipped_ct[PAGES_OFFSET as usize + PAGE_NONCE_LEN] ^= 0x01;
        mem.write_bytes(path, flipped_ct);
        assert!(Container::open_with(good_vfs.clone(), path, &oopts).is_err());

        // 1-bit flip in MAC tag (last byte of page 1's 32-byte tag).
        let mut flipped_tag = original.clone();
        let tag_last = PAGES_OFFSET as usize + 4096 + PAGE_BLOCK_OVERHEAD - 1;
        flipped_tag[tag_last] ^= 0x80;
        mem.write_bytes(path, flipped_tag);
        assert!(Container::open_with(good_vfs.clone(), path, &oopts).is_err());

        // Truncate 1 byte off the MAC tag -> recovery detects short committed file.
        let mut truncated = original.clone();
        truncated.pop();
        mem.write_bytes(path, truncated);
        assert!(Container::open_with(good_vfs.clone(), path, &oopts).is_err());

        // Direct read_at on a truncated page returns InvalidData.
        let f = good_vfs.open(path, OpenMode::ReadOnly).expect("open raw");
        let mut page_buf = vec![0u8; 4096];
        let io_err = f.read_at(PAGES_OFFSET, &mut page_buf).expect_err("truncated read must fail");
        assert_eq!(io_err.kind(), io::ErrorKind::InvalidData);
        drop(f);

        // Unaligned write and truncate rejected with InvalidInput.
        mem.write_bytes(path, original);
        let rw = good_vfs.open(path, OpenMode::ReadWrite).expect("open rw");
        assert_eq!(
            rw.write_at(PAGES_OFFSET + 1, &[0u8; 4096]).expect_err("unaligned write").kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            rw.set_len(PAGES_OFFSET + 10).expect_err("unaligned truncate").kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn dual_slot_recovery_after_torn_slot_on_encrypted_container() {
        let mem = MemVfs::new();
        let key = EncryptionKey::from_raw([0x42u8; 32]);
        let path = Path::new("/torn.pga");
        let vfs = Arc::new(EncryptedVfs::new(mem.clone(), key));
        let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };

        let c = Container::create_with(vfs.clone(), path, &copts).expect("create");
        // Commit 2 writes slot 1.
        let mut w = c.begin_write().expect("w2");
        let d2 = w.put(w.directory_root(), b"alpha", b"commit-two").expect("put").root;
        w.set_directory_root(d2);
        let seq2 = w.commit().expect("c2");
        assert_eq!(seq2, CommitSeq(2));
        // Commit 3 writes slot 0.
        let mut w = c.begin_write().expect("w3");
        let d3 = w.put(w.directory_root(), b"alpha", b"commit-three").expect("put").root;
        w.set_directory_root(d3);
        let seq3 = w.commit().expect("c3");
        assert_eq!(seq3, CommitSeq(3));
        c.close().expect("close");

        // Simulate a torn superblock write in slot 0 (leaving slot 1 valid at commit 2).
        let mut raw = mem.read_bytes(path).expect("raw");
        raw[40..92].fill(0);
        mem.write_bytes(path, raw);

        let oopts = OpenOptions { verify: VerifyLevel::Full, sync: SyncMode::Off, ..OpenOptions::default() };
        let recovered = Container::open_with(vfs.clone(), path, &oopts).expect("recover slot 1");
        assert_eq!(recovered.commit_seq(), CommitSeq(2));
        assert_eq!(recovered.recovery_report().chosen_slot, 1);
        assert_eq!(
            recovered.snapshot().directory().get(b"alpha").expect("get"),
            Some(b"commit-two".to_vec())
        );
        recovered.close().expect("close recovered");

        // Unencrypted container remains completely unaffected (no FEATURE_ENCRYPTED_PAGES bit).
        let plain_mem = Arc::new(MemVfs::new());
        let plain_path = Path::new("/plain.pga");
        let plain = Container::create_with(plain_mem.clone(), plain_path, &copts).expect("plain create");
        assert_eq!(plain.superblock().feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
        let mut pw = plain.begin_write().expect("plain write");
        let pd = pw.put(pw.directory_root(), b"k", b"plain-v").expect("plain put").root;
        pw.set_directory_root(pd);
        pw.commit().expect("plain commit");
        plain.close().expect("plain close");
        let plain_reopen = Container::open_with(plain_mem, plain_path, &oopts).expect("plain reopen");
        assert_eq!(plain_reopen.superblock().feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
        assert_eq!(
            plain_reopen.snapshot().directory().get(b"k").expect("plain get"),
            Some(b"plain-v".to_vec())
        );
    }

    #[test]
    fn partial_reads_and_page_swapping_behave_securely() {
        let mem = MemVfs::new();
        let key = EncryptionKey::from_raw([0x77u8; 32]);
        let path = Path::new("/swap.pga");
        let vfs = Arc::new(EncryptedVfs::new(mem.clone(), key));
        let f = vfs.open(path, OpenMode::CreateNew).expect("create");
        let sb = Superblock::new_empty(4096, DatabaseUuid([9u8; 16]), 123);
        let mut hdr = sb.encode().expect("encode");
        hdr.resize(PAGES_OFFSET as usize, 0);
        f.write_all_at(0, &hdr).expect("hdr");
        let p1 = vec![0xAAu8; 4096];
        let p2 = vec![0xBBu8; 4096];
        f.write_all_at(PAGES_OFFSET, &p1).expect("p1");
        f.write_all_at(PAGES_OFFSET + 4096, &p2).expect("p2");

        // Partial read across the boundary between page 1 and page 2.
        let mut mid = [0u8; 16];
        assert_eq!(f.read_at(PAGES_OFFSET + 4088, &mut mid).expect("partial"), 16);
        assert_eq!(&mid[..8], &[0xAAu8; 8]);
        assert_eq!(&mid[8..], &[0xBBu8; 8]);

        // Swap encrypted physical blocks of page 1 and page 2 -> page_id binding rejects both.
        let mut raw = mem.read_bytes(path).expect("raw");
        let phys_ps = 4096 + PAGE_BLOCK_OVERHEAD;
        let off1 = PAGES_OFFSET as usize;
        let off2 = off1 + phys_ps;
        let b1 = raw[off1..off1 + phys_ps].to_vec();
        let b2 = raw[off2..off2 + phys_ps].to_vec();
        raw[off1..off1 + phys_ps].copy_from_slice(&b2);
        raw[off2..off2 + phys_ps].copy_from_slice(&b1);
        mem.write_bytes(path, raw);
        drop(f);

        // Reopen because `MemVfs::write_bytes` replaces the path with a new inode.
        let f2 = vfs.open(path, OpenMode::ReadOnly).expect("reopen swapped");
        let mut out = vec![0u8; 4096];
        assert_eq!(f2.read_at(PAGES_OFFSET, &mut out).expect_err("swapped p1").kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            f2.read_at(PAGES_OFFSET + 4096, &mut out).expect_err("swapped p2").kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn set_crypto_identity_validates_and_rejects_mismatch() {
        let mem = MemVfs::new();
        let key = EncryptionKey::from_raw([0x33u8; 32]);
        let vfs = Arc::new(EncryptedVfs::new(mem, key));
        let path = Path::new("/id.pga");
        let f = vfs.open(path, OpenMode::CreateNew).expect("create");
        assert_eq!(
            f.set_crypto_identity(DatabaseUuid([1u8; 16]), 1000).expect_err("bad ps").kind(),
            io::ErrorKind::InvalidInput
        );
        f.set_crypto_identity(DatabaseUuid([1u8; 16]), 4096).expect("seed");
        // Idempotent with matching identity.
        f.set_crypto_identity(DatabaseUuid([1u8; 16]), 4096).expect("same");
        // Reject mismatched UUID or page size.
        assert_eq!(
            f.set_crypto_identity(DatabaseUuid([2u8; 16]), 4096).expect_err("diff uuid").kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            f.set_crypto_identity(DatabaseUuid([1u8; 16]), 8192).expect_err("diff ps").kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn compact_and_export_preserve_encryption_and_leak_zero_plaintext() {
        use crate::container::CompactOptions;
        use crate::export::{ExportBuilder, ExportOptions};
        use crate::roots::NoNestedRoots;

        let mem = MemVfs::new();
        let good_key = EncryptionKey::from_raw([0x55u8; 32]);
        let wrong_key = EncryptionKey::from_raw([0x66u8; 32]);
        let base_dyn: Arc<dyn Vfs> = Arc::new(mem.clone());
        let enc_vfs: Arc<dyn Vfs> = Arc::new(EncryptedVfs::new(base_dyn.clone(), good_key.clone()));
        assert!(enc_vfs.is_encrypted());
        let wrong_vfs: Arc<dyn Vfs> = Arc::new(EncryptedVfs::new(base_dyn.clone(), wrong_key));
        let src_path = Path::new("/enc_compact.pga");
        let exp_path = Path::new("/enc_export.pga");
        let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
        let oopts = OpenOptions { verify: VerifyLevel::Full, sync: SyncMode::Off, ..OpenOptions::default() };

        let secret = b"SUPER_SECRET_COMPACT_EXPORT_PAYLOAD_12345";
        let old_secret = b"RETIRED_DEAD_PAGE_SECRET_MARKER_99999";

        let c = Container::create_with(enc_vfs.clone(), src_path, &copts).expect("create");
        {
            let mut w = c.begin_write().expect("w1");
            let d = w.put(w.directory_root(), b"dead", old_secret).expect("put dead").root;
            w.set_directory_root(d);
            w.commit().expect("c1");
        }
        {
            let mut w = c.begin_write().expect("w2");
            let d = w.put(w.directory_root(), b"live", secret).expect("put live").root;
            let d = w.put(d, b"dead", b"overwritten").expect("overwrite").root;
            w.set_directory_root(d);
            w.commit().expect("c2");
        }

        // Compact via Arc<dyn Vfs> wrapping EncryptedVfs.
        let _rep = c.compact(&NoNestedRoots, &CompactOptions::default()).expect("compact");
        c.close().expect("close");

        let compacted_raw = mem.read_bytes(src_path).expect("compacted raw");
        let sb0 = *Superblock::decode(&compacted_raw[..SUPERBLOCK_SLOT_SIZE])
            .expect("dec0")
            .valid()
            .expect("valid0");
        assert_ne!(sb0.feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
        for needle in [secret.as_slice(), old_secret.as_slice(), b"overwritten", b"PGAp"] {
            assert!(
                !compacted_raw.windows(needle.len()).any(|w| w == needle),
                "compacted raw file leaked plaintext"
            );
        }

        // Wrong key and missing key fail closed on compacted file.
        let wrong_err = Container::open_with(wrong_vfs.clone(), src_path, &oopts).expect_err("wrong key must fail");
        assert!(
            wrong_err.message.contains("authentication")
                || wrong_err.detail.as_deref().unwrap_or("").contains("authentication"),
            "unexpected wrong-key error: {wrong_err:?}"
        );
        assert_eq!(Container::open_with(base_dyn.clone(), src_path, &oopts).unwrap_err().sqlstate.code(), "XX001");
        assert_eq!(mem.read_bytes(src_path).expect("after reject"), compacted_raw);

        // Reopen compacted file with the right key and read rows.
        let reopened = Container::open_with(enc_vfs.clone(), src_path, &oopts).expect("reopen compacted");
        assert_eq!(reopened.snapshot().directory().get(b"live").expect("get"), Some(secret.to_vec()));
        assert_eq!(reopened.snapshot().directory().get(b"dead").expect("get"), Some(b"overwritten".to_vec()));

        // Export via ExportBuilder on EncryptedVfs (buffer small enough to trigger flush before finish).
        let snap = reopened.snapshot();
        let ex_opts = ExportOptions {
            page_size: 4096,
            sync: SyncMode::Off,
            buffer_bytes: 1024,
            ..ExportOptions::default()
        };
        let mut builder = ExportBuilder::create(enc_vfs.clone(), exp_path, &ex_opts).expect("export create");
        let new_dir = builder
            .copy_directory(&snap, snap.directory_root(), &NoNestedRoots)
            .expect("copy dir");
        builder.finish(new_dir).expect("export finish");
        reopened.close().expect("close reopened");

        let exported_raw = mem.read_bytes(exp_path).expect("exported raw");
        let esb0 = *Superblock::decode(&exported_raw[..SUPERBLOCK_SLOT_SIZE])
            .expect("edec0")
            .valid()
            .expect("evalid0");
        assert_ne!(esb0.feature_flags & FEATURE_ENCRYPTED_PAGES, 0);
        for needle in [secret.as_slice(), old_secret.as_slice(), b"overwritten", b"PGAp"] {
            assert!(
                !exported_raw.windows(needle.len()).any(|w| w == needle),
                "exported raw file leaked plaintext"
            );
        }

        // Wrong key and missing key fail closed on exported file.
        let wrong_exp_err = Container::open_with(wrong_vfs, exp_path, &oopts).expect_err("wrong key must fail");
        assert!(
            wrong_exp_err.message.contains("authentication")
                || wrong_exp_err.detail.as_deref().unwrap_or("").contains("authentication"),
            "unexpected wrong-key export error: {wrong_exp_err:?}"
        );
        assert_eq!(Container::open_with(base_dyn, exp_path, &oopts).unwrap_err().sqlstate.code(), "XX001");
        assert_eq!(mem.read_bytes(exp_path).expect("after exp reject"), exported_raw);

        // Reopen exported file with the right key.
        let exp_reopened = Container::open_with(enc_vfs, exp_path, &oopts).expect("reopen exported");
        assert_eq!(exp_reopened.snapshot().directory().get(b"live").expect("get"), Some(secret.to_vec()));
        assert_eq!(exp_reopened.snapshot().directory().get(b"dead").expect("get"), Some(b"overwritten".to_vec()));
        exp_reopened.close().expect("close exported");
    }

    #[test]
    fn fresh_csprng_nonce_prevents_reuse_across_rewrites_and_compaction() {
        let key = EncryptionKey::from_raw([0x88u8; 32]);
        let uuid = DatabaseUuid([0x12u8; 16]);
        let (enc, mac) = derive_file_key_material(&key, uuid);
        let p1 = vec![0x41u8; 4096];
        let p2 = vec![0x42u8; 4096];
        let mut b1 = vec![0u8; 4096 + PAGE_BLOCK_OVERHEAD];
        let mut b2 = vec![0u8; 4096 + PAGE_BLOCK_OVERHEAD];
        let mut b3 = vec![0u8; 4096 + PAGE_BLOCK_OVERHEAD];

        encrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &p1, &mut b1).expect("enc1");
        encrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &p1, &mut b2).expect("enc2");
        encrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &p2, &mut b3).expect("enc3");

        assert_ne!(&b1[..PAGE_NONCE_LEN], &b2[..PAGE_NONCE_LEN]);
        assert_ne!(&b1[..PAGE_NONCE_LEN], &b3[..PAGE_NONCE_LEN]);
        assert_ne!(
            &b1[PAGE_NONCE_LEN..PAGE_NONCE_LEN + 4096],
            &b2[PAGE_NONCE_LEN..PAGE_NONCE_LEN + 4096]
        );

        let mut out = vec![0u8; 4096];
        decrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &b1, &mut out).expect("dec1");
        assert_eq!(out, p1);
        decrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &b3, &mut out).expect("dec3");
        assert_eq!(out, p2);

        // Tampering with the nonce alone must fail authentication and zeroize output.
        b1[0] ^= 0x01;
        out.fill(0xFF);
        assert_eq!(
            decrypt_page_block(enc.as_bytes(), mac.as_bytes(), uuid, 1, &b1, &mut out),
            Err(EncryptedPageError::AuthenticationFailed { page_id: 1 })
        );
        assert!(out.iter().all(|&b| b == 0));
    }

    #[test]
    fn write_at_spanning_pages_offset_works_on_new_file() {
        let mem = MemVfs::new();
        let key = EncryptionKey::from_raw([0x99u8; 32]);
        let path = Path::new("/span.pga");
        let vfs = Arc::new(EncryptedVfs::new(mem, key));
        let f = vfs.open(path, OpenMode::CreateNew).expect("create");
        let sb = Superblock::new_empty(4096, DatabaseUuid([0xABu8; 16]), 456);
        let mut combined = sb.encode().expect("encode");
        combined.resize(PAGES_OFFSET as usize, 0);
        let page1 = vec![0x5Au8; 4096];
        combined.extend_from_slice(&page1);
        assert_eq!(f.write_at(0, &combined).expect("spanning write"), combined.len());

        let mut got = vec![0u8; 4096];
        assert_eq!(f.read_at(PAGES_OFFSET, &mut got).expect("read p1"), 4096);
        assert_eq!(got, page1);
    }
}
