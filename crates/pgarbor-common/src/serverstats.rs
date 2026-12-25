//! The cumulative statistics of the server and of its databases (PG `pgstat_database.c`,
//! `pgstat_io.c`, `pgstat_wal.c`, `pgstat_checkpointer.c`, `pgstat_slru.c`). Like the statistics of
//! relations they live in memory.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::iocounts::IoCounts;
use crate::relstats::StatScope;

/// Public handshake metadata for a single live client backend. No keys or DER.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsStats {
    pub version: &'static str,
    pub cipher: &'static str,
    pub bits: i32,
    pub client_dn: Option<String>,
    /// Decimal, so a certificate serial never passes through a machine integer.
    pub client_serial: Option<String>,
    pub issuer_dn: Option<String>,
}

/// The SLRUs `pg_stat_slru` lists. PGArbor has none of them; only the pages PostgreSQL's notification
/// queue would zero are counted.
pub const SLRU_NAMES: [&str; 8] = [
    "commit_timestamp",
    "multixact_member",
    "multixact_offset",
    "notify",
    "serializable",
    "subtransaction",
    "transaction",
    "other",
];

/// Where `notify` is in [`SLRU_NAMES`].
const NOTIFY_SLRU: usize = 3;

/// What `pg_stat_database` counts for one database. Times are microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DbStats {
    pub xact_commit: i64,
    pub xact_rollback: i64,
    pub blocks_read: i64,
    pub blocks_hit: i64,
    pub tuples_returned: i64,
    pub tuples_fetched: i64,
    pub tuples_inserted: i64,
    pub tuples_updated: i64,
    pub tuples_deleted: i64,
    pub deadlocks: i64,
    pub sessions: i64,
    pub session_us: i64,
    pub active_us: i64,
    pub idle_in_xact_us: i64,
    pub stats_reset: Option<i64>,
}

/// The counters of the server since each was last reset.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Server {
    pub archiver_reset: i64,
    pub bgwriter_reset: i64,
    pub checkpointer_reset: i64,
    pub wal_reset: i64,
    pub recovery_prefetch_reset: i64,
    pub io_reset: i64,
    pub slru_reset: [i64; 8],
    /// `pg_stat_slru.blks_zeroed`.
    pub slru_zeroed: [i64; 8],
    /// Checkpoints `CHECKPOINT` asked for; each is complete when it returns, as every commit is durable.
    pub checkpoints: i64,
    /// The log counts of `pg_stat_wal`.
    pub wal: IoCounts,
    /// The counts of `pg_stat_io`.
    pub io: IoCounts,
}

#[derive(Debug, Default)]
struct State {
    server: Server,
    /// Where the next entry of the notification queue would go, in bytes from its start.
    notify_head: u64,
    databases: HashMap<StatScope, DbStats>,
    /// Per backend: what it did, and up to when the time of its session is counted.
    backends: HashMap<i32, (IoCounts, i64)>,
    /// When the statistics of a subscription were last reset.
    subscription_resets: HashMap<(StatScope, u32), i64>,
}

/// Part of [`crate::relstats::StatsStore`].
#[derive(Debug)]
pub struct ServerStats {
    state: Mutex<State>,
}

impl Default for ServerStats {
    fn default() -> ServerStats {
        let now = crate::relstats::now_us();
        let server = Server {
            archiver_reset: now,
            bgwriter_reset: now,
            checkpointer_reset: now,
            wal_reset: now,
            recovery_prefetch_reset: now,
            io_reset: now,
            slru_reset: [now; 8],
            ..Server::default()
        };
        ServerStats { state: Mutex::new(State { server, ..State::default() }) }
    }
}

/// What `pg_stat_reset_shared` resets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shared {
    Archiver,
    Bgwriter,
    Checkpointer,
    Io,
    RecoveryPrefetch,
    Slru,
    Wal,
}

impl ServerStats {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn server(&self) -> Server {
        self.lock().server
    }

    pub fn database(&self, scope: StatScope) -> DbStats {
        self.lock().databases.get(&scope).copied().unwrap_or_default()
    }

    pub fn update_database(&self, scope: StatScope, f: impl FnOnce(&mut DbStats)) {
        f(self.lock().databases.entry(scope).or_default());
    }

    /// `pg_stat_reset()` and the single-object resets note when the database was reset.
    pub fn reset_database(&self, scope: StatScope, counts: bool) {
        let now = crate::relstats::now_us();
        let mut state = self.lock();
        let db = state.databases.entry(scope).or_default();
        if counts {
            *db = DbStats::default();
        }
        db.stats_reset = Some(now);
    }

    /// `pg_stat_reset_subscription_stats` for one subscription.
    pub fn reset_subscription(&self, scope: StatScope, subscription: u32) {
        let now = crate::relstats::now_us();
        self.lock().subscription_resets.insert((scope, subscription), now);
    }

    pub fn subscription_reset(&self, scope: StatScope, subscription: u32) -> Option<i64> {
        self.lock().subscription_resets.get(&(scope, subscription)).copied()
    }

    pub fn session_started(&self, scope: StatScope, pid: i32) {
        let now = crate::relstats::now_us();
        let mut state = self.lock();
        state.databases.entry(scope).or_default().sessions += 1;
        state.backends.insert(pid, (IoCounts::default(), now));
    }

    /// Take over what backend `pid` did: file work, and the time its session has lived.
    pub fn flush(&self, scope: StatScope, pid: i32, io: IoCounts) {
        let now = crate::relstats::now_us();
        let mut state = self.lock();
        state.server.io = state.server.io.plus(io);
        state.server.wal = state.server.wal.plus(io);
        let mut lived = 0;
        if let Some((counts, seen)) = state.backends.get_mut(&pid) {
            *counts = counts.plus(io);
            lived = now - std::mem::replace(seen, now);
        }
        let db = state.databases.entry(scope).or_default();
        db.blocks_read += (io.reads + io.local_reads) as i64;
        db.blocks_hit += (io.hits + io.local_hits) as i64;
        db.deadlocks += io.deadlocks as i64;
        db.session_us += lived.max(0);
        db.active_us += io.active_us as i64;
        db.idle_in_xact_us += io.idle_in_xact_us as i64;
    }

    /// The counts of a backend go with its session.
    pub fn session_ended(&self, pid: i32) {
        self.lock().backends.remove(&pid);
    }

    /// The file work of one live backend, `None` otherwise.
    pub fn backend(&self, pid: i32) -> Option<IoCounts> {
        self.lock().backends.get(&pid).map(|(counts, _)| *counts)
    }

    pub fn reset_backend(&self, pid: i32) {
        if let Some((counts, _)) = self.lock().backends.get_mut(&pid) {
            *counts = IoCounts::default();
        }
    }

    pub fn checkpoint(&self) {
        self.lock().server.checkpoints += 1;
    }

    pub fn reset(&self, what: Shared) {
        let now = crate::relstats::now_us();
        let server = &mut self.lock().server;
        match what {
            Shared::Archiver => server.archiver_reset = now,
            Shared::Bgwriter => server.bgwriter_reset = now,
            Shared::Checkpointer => (server.checkpointer_reset, server.checkpoints) = (now, 0),
            Shared::Io => (server.io_reset, server.io) = (now, IoCounts::default()),
            Shared::RecoveryPrefetch => server.recovery_prefetch_reset = now,
            Shared::Slru => (server.slru_reset, server.slru_zeroed) = ([now; 8], [0; 8]),
            Shared::Wal => (server.wal_reset, server.wal) = (now, IoCounts::default()),
        }
    }

    /// `pg_stat_reset_slru(target)`: a name PostgreSQL does not know resets `other`.
    pub fn reset_slru(&self, name: &str) {
        let at = SLRU_NAMES.iter().position(|n| *n == name).unwrap_or(SLRU_NAMES.len() - 1);
        let server = &mut self.lock().server;
        (server.slru_reset[at], server.slru_zeroed[at]) = (crate::relstats::now_us(), 0);
    }

    /// Committed notifications, as `(channel length, payload length)`, go into the queue: count the
    /// pages PostgreSQL would zero for them (`asyncQueueAddEntries`).
    pub fn notify_queued(&self, entries: impl Iterator<Item = (usize, usize)>) {
        const PAGE: u64 = 8192;
        // An entry without channel and payload, aligned.
        const EMPTY: u64 = 24;
        let mut state = self.lock();
        let State { server, notify_head, .. } = &mut *state;
        let zeroed = &mut server.slru_zeroed[NOTIFY_SLRU];
        for (channel, payload) in entries {
            let length = (18 + channel + payload).next_multiple_of(8) as u64;
            if *notify_head == 0 {
                *zeroed += 1;
            }
            loop {
                let offset = *notify_head % PAGE;
                let fits = offset + length <= PAGE;
                let end = if fits { offset + length } else { PAGE };
                if end + EMPTY <= PAGE {
                    *notify_head += end - offset;
                } else {
                    *notify_head += PAGE - offset;
                    *zeroed += 1;
                }
                // What did not fit goes to the next page; no entry is as long as a page.
                if fits || offset == 0 {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod notify_tests {
    use super::*;

    #[test]
    fn large_notifications_take_a_new_page_each() {
        let stats = ServerStats::default();
        let zeroed = || stats.server().slru_zeroed[NOTIFY_SLRU];
        stats.notify_queued([(4, 4096)].into_iter());
        assert_eq!(zeroed(), 1);
        stats.notify_queued([(4, 4096)].into_iter());
        assert_eq!(zeroed(), 2);
        stats.notify_queued([(4, 1)].into_iter());
        assert_eq!(zeroed(), 2);
    }
}
