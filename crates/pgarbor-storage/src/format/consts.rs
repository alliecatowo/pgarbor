//! Format constants and address arithmetic. CONTRACT. Fully implemented.
//!
//! File layout (ARCHITECTURE §5):
//! ```text
//! offset 0     : superblock slot 0 (4096 bytes)
//! offset 4096  : superblock slot 1 (4096 bytes)
//! offset 8192  : page 1, then page 2 at 8192 + page_size, ...
//! PageId n (n >= 1) lives at 8192 + (n - 1) * page_size. PageId 0 = "no page".
//! ```
//! `page_count` in the superblock = highest allocated PageId = number of pages in use; the valid
//! file length is `file_len_for(page_size, page_count)`. Bytes past it are uncommitted garbage.
use pgarbor_common::PageId;

// CONTRACT
pub const SUPERBLOCK_MAGIC: [u8; 8] = *b"PGARBOR\0";
// CONTRACT
/// The only format version this build reads and writes.
pub const FORMAT_VERSION: u32 = 1;
// CONTRACT
pub const SUPERBLOCK_SLOT_SIZE: usize = 4096;
// CONTRACT
pub const SUPERBLOCK_SLOTS: usize = 2;
// CONTRACT
/// Byte offset of page 1 (size of the superblock area).
pub const PAGES_OFFSET: u64 = 8192;
// CONTRACT
/// Number of meaningful bytes in a superblock slot (fields + crc); the rest of the slot is zero.
pub const SUPERBLOCK_ENCODED_LEN: usize = 92;
// CONTRACT
pub const DEFAULT_PAGE_SIZE: u32 = 8192;
// CONTRACT
pub const MIN_PAGE_SIZE: u32 = 4096;
// CONTRACT
pub const MAX_PAGE_SIZE: u32 = 65536;
// CONTRACT
/// Page header magic: the bytes `b"PGAp"` read as a little-endian u32.
pub const PAGE_MAGIC: u32 = u32::from_le_bytes(*b"PGAp");
// CONTRACT
pub const PAGE_HEADER_LEN: usize = 32;
// CONTRACT
/// Feature flag bits 32..63 are "required": a reader that does not know a set required bit must
/// refuse to open the file. Bits 0..31 are "compatible" and ignored when unknown.
pub const FEATURE_REQUIRED_MASK: u64 = 0xFFFF_FFFF_0000_0000;
// CONTRACT
/// Required: rows may be stored out of the order of their row ids (row header flags 0x10 and 0x40,
/// amendment `exec-row-order`). Every file this build creates or commits to carries it, so a build
/// that cannot read such rows refuses the file when it opens it.
pub const FEATURE_ROW_PLACEMENT: u64 = 1 << 32;
// CONTRACT
/// Feature bits this build understands.
pub const KNOWN_FEATURES: u64 =
    FEATURE_ROW_PLACEMENT | FEATURE_LONG_VALUES | FEATURE_LONG_KEYS | FEATURE_PREPARED_XACTS | FEATURE_PAGE_ROOM | FEATURE_COMPOSITE_VERSIONS
    | FEATURE_BUILTIN_FAMILY_MEMBERS | FEATURE_HISTORY_RECLAIM | FEATURE_ENCRYPTED_PAGES;
// CONTRACT
/// Required: data pages at file offset `>= PAGES_OFFSET` are encrypted and authenticated with
/// per-page ChaCha20 + HMAC-SHA256 via `EncryptedVfs` (amendment `storage-encryption-at-rest`).
/// Older builds fail closed instead of misreading ciphertext.
pub const FEATURE_ENCRYPTED_PAGES: u64 = 1 << 40;
// CONTRACT
/// Required: the file may contain commit history directory entries (`H` prefix) or sparse holes
/// punched from unreachable pages (amendment `storage-history-reclaim`). Set by the first history
/// write or reclaim punch; never cleared.
pub const FEATURE_HISTORY_RECLAIM: u64 = 1 << 39;
// CONTRACT
/// Required: the catalog holds a stored copy of a built-in operator family (amendment
/// `pgarbor-storage-builtin-families`), which a build that does not know it would list beside the compiled-in
/// one. Set by the `ALTER OPERATOR FAMILY` that stores one; never cleared. Bit 37 is [`FEATURE_COMPOSITE_VERSIONS`].
pub const FEATURE_BUILTIN_FAMILY_MEMBERS: u64 = 1 << 38;
// CONTRACT
/// Required: some stored composite value carries the version of its row type (amendment
/// `pgarbor-types-attribute-versions`), which older builds cannot read. Set by the commit that writes the
/// first one; never cleared.
pub const FEATURE_COMPOSITE_VERSIONS: u64 = 1 << 37;
// CONTRACT
/// Required: some table records the room on its pages, which a build that does not know it would overfill
/// (amendment `core-page-space`). Set by the VACUUM that first records some; never cleared.
pub const FEATURE_PAGE_ROOM: u64 = 1 << 36;
/// The directory may hold transactions of two-phase commit: a build that does not know them would let
/// others write the rows they have locked. Set by the first `PREPARE TRANSACTION`.
pub const FEATURE_PREPARED_XACTS: u64 = 1 << 35;
// CONTRACT
/// Required: some heap row has a header that lists its long values (amendment `exec-toast-values`). Set by
/// the first commit after such a row was written; never cleared.
pub const FEATURE_LONG_VALUES: u64 = 1 << 33;
// CONTRACT
/// Required: some tree has a key stored under a stand-in (`btree::long_key`, amendment
/// `pgarbor-storage-long-keys`). Set by the commit that writes the first one; never cleared.
pub const FEATURE_LONG_KEYS: u64 = 1 << 34;
// CONTRACT
/// Largest value length representable in a leaf cell (`vlen` is u32).
pub const MAX_VALUE_LEN: u64 = u32::MAX as u64;

// CONTRACT
/// Kind byte of a page header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub enum PageKind {
    /// B+tree leaf node (level 0).
    Leaf = 1,
    /// B+tree internal node (level >= 1).
    Internal = 2,
    /// One link of an overflow-value chain.
    Overflow = 3,
    /// Reserved for a future free-list (format v1 never writes it).
    FreeList = 4,
}

impl PageKind {
    pub fn from_u8(b: u8) -> Option<PageKind> {
        match b {
            1 => Some(PageKind::Leaf),
            2 => Some(PageKind::Internal),
            3 => Some(PageKind::Overflow),
            4 => Some(PageKind::FreeList),
            _ => None,
        }
    }
    pub fn as_u8(self) -> u8 {
        self as u8
    }
    pub fn name(self) -> &'static str {
        match self {
            PageKind::Leaf => "leaf",
            PageKind::Internal => "internal",
            PageKind::Overflow => "overflow",
            PageKind::FreeList => "freelist",
        }
    }
}

// CONTRACT
/// Power of two within [MIN_PAGE_SIZE, MAX_PAGE_SIZE].
pub fn is_valid_page_size(page_size: u32) -> bool {
    page_size.is_power_of_two() && (MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&page_size)
}

// CONTRACT
/// Byte offset of page `id` (`id.0 >= 1`). Caller guarantees `id` is not `PageId::NONE`.
pub fn page_offset(page_size: u32, id: PageId) -> u64 {
    debug_assert!(id.0 >= 1);
    PAGES_OFFSET + (id.0.saturating_sub(1)) * page_size as u64
}

// CONTRACT
/// Byte offset of superblock slot `slot` (0 or 1).
pub fn slot_offset(slot: usize) -> u64 {
    (slot * SUPERBLOCK_SLOT_SIZE) as u64
}

// CONTRACT
/// Exact committed file length for `page_count` pages.
pub fn file_len_for(page_size: u32, page_count: u64) -> u64 {
    PAGES_OFFSET + page_count * page_size as u64
}

/// Largest page count whose file length fits a signed OS file offset. Reserve one page
/// for the next allocation; writers separately refuse exhausted allocation/sequence counters.
/// Caller supplies a validated nonzero page size.
pub fn max_page_count(page_size: u32) -> u64 {
    (i64::MAX as u64 - PAGES_OFFSET) / u64::from(page_size)
}

// CONTRACT
/// Maximum payload bytes in one page.
pub fn payload_capacity(page_size: u32) -> usize {
    page_size as usize - PAGE_HEADER_LEN
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offsets() {
        assert_eq!(page_offset(8192, PageId(1)), 8192);
        assert_eq!(page_offset(8192, PageId(3)), 8192 + 2 * 8192);
        assert_eq!(page_offset(4096, PageId(2)), 8192 + 4096);
        assert_eq!(file_len_for(8192, 0), 8192);
        assert!(is_valid_page_size(8192) && !is_valid_page_size(8000) && !is_valid_page_size(2048));
        assert_eq!(&PAGE_MAGIC.to_le_bytes(), b"PGAp");
    }
}
