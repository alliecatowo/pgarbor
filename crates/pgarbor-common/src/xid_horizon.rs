//! Where the transaction ids of a database file begin, and how old they can be.
//!
//! A new file starts where `initdb` of PostgreSQL 18.6 leaves a cluster: the next id is
//! [`FRESH_NEXT_XID`] and everything older than [`FRESH_OLDEST_XID`] (`datfrozenxid` of every
//! database) is frozen. A file written before this kept ids from `FirstNormalTransactionId` on, and
//! keeps them: its oldest id is [`FIRST_NORMAL_XID`].

/// `NextXID` of a fresh cluster (`pg_controldata`).
pub const FRESH_NEXT_XID: u64 = 752;
/// `oldestXID` and every `datfrozenxid` of a fresh cluster.
pub const FRESH_OLDEST_XID: u64 = 744;
/// PostgreSQL's `FirstNormalTransactionId`.
pub const FIRST_NORMAL_XID: u64 = 3;
