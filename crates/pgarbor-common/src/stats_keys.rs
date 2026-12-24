//! Keys of the planner statistics (amendment `pgarbor-catalog-statistics-writes`). The rows are catalog rows,
//! but writing them is no change of the schema: they have a stamp of their own beside `cat:version`.

use crate::SpaceId;

/// Kind byte (space 1) of a statistics row.
pub const STATS_KIND: u8 = b's';

/// Space-3 key of the stamp: `u64` BE, another value after every change of a statistics row.
pub fn stats_stamp_key() -> Vec<u8> {
    let mut k = SpaceId::BRANCH_META.prefix().to_vec();
    k.extend_from_slice(b"cat:stats");
    k
}

/// Space-3 key of the stamp of a transaction's own writes, which no commit keeps. It is apart from
/// [`stats_stamp_key`], so that the transaction still finds the statistics others commit.
pub fn own_stats_stamp_key() -> Vec<u8> {
    let mut k = stats_stamp_key();
    k.extend_from_slice(b":own");
    k
}

/// True for the key of a statistics row.
pub fn is_stats_row_key(key: &[u8]) -> bool {
    key.strip_prefix(&SpaceId::CATALOG.prefix()).is_some_and(|rest| rest.first() == Some(&STATS_KIND))
}

/// True for a statistics row and for the stamps.
pub fn is_stats_key(key: &[u8]) -> bool {
    is_stats_row_key(key) || key == stats_stamp_key() || key == own_stats_stamp_key()
}
