//! Built-in connection pooler primitives (Pillar 5).
//!
//! Provides a bounded, synchronous backend connection pool backed by `Mutex` + `Condvar`
//! with panic-safe RAII checkout guards (`PoolGuard`) and per-client session/transaction
//! state tracking (`ClientPoolState`).
//!
//! * In [`PoolMode::Session`], a client keeps its checked-out backend until disconnect
//!   (`ClientPoolState::release` or drop).
//! * In [`PoolMode::Transaction`], a client checks out a backend when work starts and
//!   returns it (running `reset_sql`, e.g. `DISCARD ALL`) as soon as the transaction ends
//!   (`COMMIT`, `ROLLBACK`, `PREPARE TRANSACTION`, or `ReadyForQuery('I')`).
use pgarbor::TxnStatus;
use pgarbor_common::{PgError, SqlState};
use std::collections::VecDeque;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::error::WireError;

/// Default SQL statement executed when a backend is returned to the pool.
pub const DEFAULT_RESET_SQL: &str = "DISCARD ALL";

/// Default maximum number of idle/active backends in a pool.
pub const DEFAULT_MAX_BACKENDS: usize = 16;

/// Default maximum number of clients allowed to wait concurrently.
pub const DEFAULT_MAX_WAITERS: usize = 64;

/// Default timeout when waiting for a backend to become available.
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Pooling mode controlling when a checked-out backend returns to the pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PoolMode {
    /// Keep one backend pinned for the lifetime of the client session.
    #[default]
    Session,
    /// Return the backend after each completed transaction (or standalone statement).
    Transaction,
}

impl PoolMode {
    /// Parse a pool mode string (`"session"` or `"transaction"`, case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, PoolError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "session" => Ok(PoolMode::Session),
            "transaction" => Ok(PoolMode::Transaction),
            other => Err(PoolError::InvalidConfig(format!(
                "invalid pool mode \"{other}\": expected \"session\" or \"transaction\""
            ))),
        }
    }

    /// Canonical lowercase name of this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            PoolMode::Session => "session",
            PoolMode::Transaction => "transaction",
        }
    }
}

impl fmt::Display for PoolMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configuration for a [`ConnectionPool`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolConfig {
    /// Whether backends are pinned per session or per transaction.
    pub mode: PoolMode,
    /// Maximum number of backends managed by the pool.
    pub max_backends: usize,
    /// Maximum number of concurrent waiters before rejecting new acquires.
    pub max_waiters: usize,
    /// Maximum time a caller waits for an idle backend.
    pub wait_timeout: Duration,
    /// SQL executed to reset a backend when it is returned to the pool.
    pub reset_sql: String,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            mode: PoolMode::Session,
            max_backends: DEFAULT_MAX_BACKENDS,
            max_waiters: DEFAULT_MAX_WAITERS,
            wait_timeout: DEFAULT_WAIT_TIMEOUT,
            reset_sql: DEFAULT_RESET_SQL.to_string(),
        }
    }
}

impl PoolConfig {
    /// Validate pool configuration bounds.
    pub fn validate(&self) -> Result<(), PoolError> {
        if self.max_backends == 0 {
            return Err(PoolError::InvalidConfig(
                "max_backends must be at least 1".to_string(),
            ));
        }
        Ok(())
    }
}

/// Errors returned by [`ConnectionPool`] operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolError {
    /// Pool configuration is invalid.
    InvalidConfig(String),
    /// Timed out waiting for an available backend.
    Timeout { waited: Duration },
    /// Too many clients are already waiting for a backend.
    TooManyWaiters { max_waiters: usize },
    /// The pool has been closed and no longer accepts checkouts.
    Closed,
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PoolError::InvalidConfig(msg) => write!(f, "invalid pool configuration: {msg}"),
            PoolError::Timeout { waited } => {
                write!(f, "connection pool timeout after {} ms", waited.as_millis())
            }
            PoolError::TooManyWaiters { max_waiters } => {
                write!(f, "connection pool waiter queue full (limit: {max_waiters})")
            }
            PoolError::Closed => f.write_str("connection pool is closed"),
        }
    }
}

impl std::error::Error for PoolError {}

impl PoolError {
    /// Convert this pool error to a PostgreSQL error (`PgError`).
    pub fn to_pg_error(&self) -> PgError {
        match self {
            PoolError::InvalidConfig(msg) => {
                PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg.clone())
            }
            PoolError::Timeout { waited } => PgError::new(
                SqlState::TOO_MANY_CONNECTIONS,
                format!("connection pool acquire timed out after {} ms", waited.as_millis()),
            ),
            PoolError::TooManyWaiters { max_waiters } => PgError::new(
                SqlState::TOO_MANY_CONNECTIONS,
                format!("connection pool waiter queue full (limit: {max_waiters})"),
            ),
            PoolError::Closed => PgError::new(
                SqlState::ADMIN_SHUTDOWN,
                "connection pool is closed",
            ),
        }
    }
}

impl From<PoolError> for WireError {
    fn from(err: PoolError) -> Self {
        WireError::Pg(err.to_pg_error())
    }
}

/// Atomic pool metrics and gauges.
#[derive(Debug, Default)]
pub struct PoolStats {
    pub active: AtomicUsize,
    pub idle: AtomicUsize,
    pub waiters: AtomicUsize,
    pub acquires_total: AtomicU64,
    pub waits_total: AtomicU64,
    pub timeouts_total: AtomicU64,
    pub resets_total: AtomicU64,
}

impl PoolStats {
    /// Capture a point-in-time snapshot of all counters.
    pub fn snapshot(&self) -> PoolStatsSnapshot {
        PoolStatsSnapshot {
            active: self.active.load(Ordering::Acquire),
            idle: self.idle.load(Ordering::Acquire),
            waiters: self.waiters.load(Ordering::Acquire),
            acquires_total: self.acquires_total.load(Ordering::Relaxed),
            waits_total: self.waits_total.load(Ordering::Relaxed),
            timeouts_total: self.timeouts_total.load(Ordering::Relaxed),
            resets_total: self.resets_total.load(Ordering::Relaxed),
        }
    }
}

/// Point-in-time copy of [`PoolStats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStatsSnapshot {
    pub active: usize,
    pub idle: usize,
    pub waiters: usize,
    pub acquires_total: u64,
    pub waits_total: u64,
    pub timeouts_total: u64,
    pub resets_total: u64,
}

/// Optional callback invoked on a backend before it returns to the idle queue.
pub type ResetCallback<T> = Arc<dyn Fn(&mut T, &str) -> Result<(), String> + Send + Sync>;

struct PoolState<T> {
    idle: VecDeque<T>,
    active: usize,
    waiters: usize,
    closed: bool,
}

struct PoolInner<T> {
    config: PoolConfig,
    state: Mutex<PoolState<T>>,
    cv: Condvar,
    stats: PoolStats,
    reset_fn: Option<ResetCallback<T>>,
}

/// Thread-safe, bounded backend connection pool.
///
/// Cloning a `ConnectionPool` shares the same underlying pool state.
pub struct ConnectionPool<T> {
    inner: Arc<PoolInner<T>>,
}

impl<T> Clone for ConnectionPool<T> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

impl<T> fmt::Debug for ConnectionPool<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionPool")
            .field("config", &self.inner.config)
            .field("stats", &self.inner.stats.snapshot())
            .finish()
    }
}

impl<T> ConnectionPool<T> {
    /// Create a pool pre-populated with `backends`.
    pub fn new(config: PoolConfig, backends: Vec<T>) -> Result<Self, PoolError> {
        Self::new_with_reset(config, backends, None)
    }

    /// Create a pool with an optional reset hook executed on every backend return.
    pub fn new_with_reset(
        config: PoolConfig,
        backends: Vec<T>,
        reset_fn: Option<ResetCallback<T>>,
    ) -> Result<Self, PoolError> {
        config.validate()?;
        if backends.len() > config.max_backends {
            return Err(PoolError::InvalidConfig(format!(
                "initial backend count {} exceeds max_backends {}",
                backends.len(),
                config.max_backends
            )));
        }
        let idle_len = backends.len();
        let stats = PoolStats::default();
        stats.idle.store(idle_len, Ordering::Release);
        Ok(Self {
            inner: Arc::new(PoolInner {
                config,
                state: Mutex::new(PoolState {
                    idle: VecDeque::from(backends),
                    active: 0,
                    waiters: 0,
                    closed: false,
                }),
                cv: Condvar::new(),
                stats,
                reset_fn,
            }),
        })
    }

    /// Return the pool configuration.
    pub fn config(&self) -> &PoolConfig {
        &self.inner.config
    }

    /// Return the pool statistics counters.
    pub fn stats(&self) -> &PoolStats {
        &self.inner.stats
    }

    /// Acquire a backend using [`PoolConfig::wait_timeout`].
    pub fn acquire(&self) -> Result<PoolGuard<T>, PoolError> {
        self.acquire_timeout(self.inner.config.wait_timeout)
    }

    /// Attempt to acquire an idle backend without waiting.
    pub fn try_acquire(&self) -> Result<PoolGuard<T>, PoolError> {
        self.acquire_timeout(Duration::ZERO)
    }

    /// Acquire a backend, waiting up to `timeout` if none is currently idle.
    pub fn acquire_timeout(&self, timeout: Duration) -> Result<PoolGuard<T>, PoolError> {
        let start = Instant::now();
        let deadline = start + timeout;
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err(PoolError::Closed);
        }
        if let Some(backend) = state.idle.pop_front() {
            state.active += 1;
            self.sync_gauges(&state);
            self.inner.stats.acquires_total.fetch_add(1, Ordering::Relaxed);
            return Ok(PoolGuard {
                pool: self.clone(),
                backend: Some(backend),
                discard: false,
            });
        }
        if timeout.is_zero() {
            self.inner.stats.timeouts_total.fetch_add(1, Ordering::Relaxed);
            return Err(PoolError::Timeout { waited: start.elapsed() });
        }
        if state.waiters >= self.inner.config.max_waiters {
            return Err(PoolError::TooManyWaiters {
                max_waiters: self.inner.config.max_waiters,
            });
        }
        state.waiters += 1;
        self.inner.stats.waiters.store(state.waiters, Ordering::Release);
        self.inner.stats.waits_total.fetch_add(1, Ordering::Relaxed);
        loop {
            if state.closed {
                state.waiters = state.waiters.saturating_sub(1);
                self.inner.stats.waiters.store(state.waiters, Ordering::Release);
                return Err(PoolError::Closed);
            }
            if let Some(backend) = state.idle.pop_front() {
                state.waiters = state.waiters.saturating_sub(1);
                state.active += 1;
                self.sync_gauges(&state);
                self.inner.stats.acquires_total.fetch_add(1, Ordering::Relaxed);
                return Ok(PoolGuard {
                    pool: self.clone(),
                    backend: Some(backend),
                    discard: false,
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                state.waiters = state.waiters.saturating_sub(1);
                self.inner.stats.waiters.store(state.waiters, Ordering::Release);
                self.inner.stats.timeouts_total.fetch_add(1, Ordering::Relaxed);
                return Err(PoolError::Timeout { waited: start.elapsed() });
            }
            let (next_state, _) = self
                .inner
                .cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next_state;
        }
    }

    /// Close the pool, rejecting future acquires and waking all waiters.
    pub fn close(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.idle.clear();
        self.sync_gauges(&state);
        self.inner.cv.notify_all();
    }

    /// Return whether the pool has been closed.
    pub fn is_closed(&self) -> bool {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    fn sync_gauges(&self, state: &PoolState<T>) {
        self.inner.stats.active.store(state.active, Ordering::Release);
        self.inner.stats.idle.store(state.idle.len(), Ordering::Release);
        self.inner.stats.waiters.store(state.waiters, Ordering::Release);
    }

    fn release_backend(&self, mut backend: T, discard: bool) {
        let mut keep = !discard;
        if keep && !self.inner.config.reset_sql.is_empty() {
            if let Some(ref reset_fn) = self.inner.reset_fn {
                self.inner.stats.resets_total.fetch_add(1, Ordering::Relaxed);
                if reset_fn(&mut backend, &self.inner.config.reset_sql).is_err() {
                    keep = false;
                }
            }
        }
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active = state.active.saturating_sub(1);
        if keep && !state.closed {
            state.idle.push_back(backend);
        }
        self.sync_gauges(&state);
        self.inner.cv.notify_one();
    }
}

/// RAII checkout guard that resets and returns its backend on drop (including unwinds).
#[derive(Debug)]
pub struct PoolGuard<T> {
    pool: ConnectionPool<T>,
    backend: Option<T>,
    discard: bool,
}

impl<T> PoolGuard<T> {
    /// Mark this backend to be discarded instead of returned to the pool on drop.
    pub fn discard(&mut self) {
        self.discard = true;
    }

    /// Whether this guard will discard its backend on drop.
    pub fn is_discarded(&self) -> bool {
        self.discard
    }
}

impl<T> Deref for PoolGuard<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // `backend` is only taken in `Drop`.
        match self.backend.as_ref() {
            Some(b) => b,
            None => std::process::abort(),
        }
    }
}

impl<T> DerefMut for PoolGuard<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // `backend` is only taken in `Drop`.
        match self.backend.as_mut() {
            Some(b) => b,
            None => std::process::abort(),
        }
    }
}

impl<T> Drop for PoolGuard<T> {
    fn drop(&mut self) {
        if let Some(backend) = self.backend.take() {
            self.pool.release_backend(backend, self.discard);
        }
    }
}

/// Per-client pooling state tracking `is_in_txn` and backend lease lifecycle.
pub struct ClientPoolState<T> {
    pool: ConnectionPool<T>,
    guard: Option<PoolGuard<T>>,
    is_in_txn: bool,
}

impl<T> ClientPoolState<T> {
    /// Create a new client pool state attached to `pool`.
    pub fn new(pool: ConnectionPool<T>) -> Self {
        Self { pool, guard: None, is_in_txn: false }
    }

    /// True if the client currently has an open transaction block.
    pub fn is_in_txn(&self) -> bool {
        self.is_in_txn
    }

    /// True if this client currently holds a checked-out backend.
    pub fn has_backend(&self) -> bool {
        self.guard.is_some()
    }

    /// Borrow the currently held backend mutably, if any.
    pub fn backend_mut(&mut self) -> Option<&mut T> {
        self.guard.as_deref_mut()
    }

    /// Ensure a backend is checked out for starting a statement or transaction.
    pub fn begin_statement(&mut self) -> Result<&mut T, PoolError> {
        if self.guard.is_none() {
            self.guard = Some(self.pool.acquire()?);
        }
        match self.guard.as_deref_mut() {
            Some(b) => Ok(b),
            None => Err(PoolError::Closed),
        }
    }

    /// Update transaction state from a PostgreSQL `ReadyForQuery` status byte.
    ///
    /// In [`PoolMode::Transaction`], `TxnStatus::Idle` (`'I'`) returns the backend to the pool.
    /// In [`PoolMode::Session`], the backend stays pinned until [`Self::release`] or drop.
    pub fn on_ready_for_query(&mut self, status: TxnStatus) {
        match status {
            TxnStatus::Idle => {
                self.is_in_txn = false;
                if self.pool.config().mode == PoolMode::Transaction {
                    self.guard = None;
                }
            }
            TxnStatus::InTransaction | TxnStatus::Failed => {
                self.is_in_txn = true;
            }
        }
    }

    /// Update transaction state after executing a SQL statement or command tag.
    ///
    /// Recognizes `BEGIN`/`START TRANSACTION` and `COMMIT`/`END`/`ROLLBACK`/`ABORT`/
    /// `PREPARE TRANSACTION` while leaving `ROLLBACK TO [SAVEPOINT]` inside the transaction.
    pub fn on_sql_finished(&mut self, sql: &str) {
        match classify_txn_sql(sql) {
            TxnSqlKind::Begin => self.is_in_txn = true,
            TxnSqlKind::End => {
                self.is_in_txn = false;
                if self.pool.config().mode == PoolMode::Transaction {
                    self.guard = None;
                }
            }
            TxnSqlKind::Other => {
                if !self.is_in_txn && self.pool.config().mode == PoolMode::Transaction {
                    self.guard = None;
                }
            }
        }
    }

    /// Explicitly release any checked-out backend (e.g., on client disconnect).
    pub fn release(&mut self) {
        self.is_in_txn = false;
        self.guard = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxnSqlKind {
    Begin,
    End,
    Other,
}

fn classify_txn_sql(sql: &str) -> TxnSqlKind {
    let mut words = sql
        .trim_start()
        .trim_end_matches(|c: char| c.is_ascii_whitespace() || c == ';')
        .split_ascii_whitespace();
    let Some(first) = words.next() else {
        return TxnSqlKind::Other;
    };
    let f = first.to_ascii_uppercase();
    match f.as_str() {
        "BEGIN" => TxnSqlKind::Begin,
        "START" => match words.next().map(|w| w.to_ascii_uppercase()).as_deref() {
            Some("TRANSACTION") => TxnSqlKind::Begin,
            _ => TxnSqlKind::Other,
        },
        "COMMIT" | "END" | "ABORT" => TxnSqlKind::End,
        "ROLLBACK" => match words.next().map(|w| w.to_ascii_uppercase()).as_deref() {
            Some("TO") => TxnSqlKind::Other,
            Some("PREPARED") => TxnSqlKind::Other,
            _ => TxnSqlKind::End,
        },
        "PREPARE" => match words.next().map(|w| w.to_ascii_uppercase()).as_deref() {
            Some("TRANSACTION") => TxnSqlKind::End,
            _ => TxnSqlKind::Other,
        },
        _ => TxnSqlKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    #[derive(Debug)]
    struct FakeBackend {
        id: usize,
        resets: usize,
        last_reset_sql: String,
    }

    fn make_pool(mode: PoolMode, count: usize, max_waiters: usize, timeout: Duration) -> ConnectionPool<FakeBackend> {
        let backends = (0..count)
            .map(|id| FakeBackend { id, resets: 0, last_reset_sql: String::new() })
            .collect();
        let reset: ResetCallback<FakeBackend> = Arc::new(|b, sql| {
            b.resets += 1;
            b.last_reset_sql = sql.to_string();
            Ok(())
        });
        ConnectionPool::new_with_reset(
            PoolConfig {
                mode,
                max_backends: count,
                max_waiters,
                wait_timeout: timeout,
                reset_sql: DEFAULT_RESET_SQL.to_string(),
            },
            backends,
            Some(reset),
        )
        .expect("pool creation")
    }

    #[test]
    fn parse_mode_and_validate_config() {
        assert_eq!(PoolMode::parse("session").expect("session"), PoolMode::Session);
        assert_eq!(PoolMode::parse(" TRANSACTION ").expect("txn"), PoolMode::Transaction);
        assert!(PoolMode::parse("statement").is_err());

        let bad = PoolConfig { max_backends: 0, ..PoolConfig::default() };
        assert!(bad.validate().is_err());

        let err = PoolError::Timeout { waited: Duration::from_millis(25) };
        let pg = err.to_pg_error();
        assert_eq!(pg.sqlstate, SqlState::TOO_MANY_CONNECTIONS);
    }

    #[test]
    fn session_mode_keeps_backend_across_idle_ready_for_query() {
        let pool = make_pool(PoolMode::Session, 1, 4, Duration::from_millis(200));
        let mut client = ClientPoolState::new(pool.clone());
        let first_id = client.begin_statement().expect("acquire").id;
        client.on_ready_for_query(TxnStatus::Idle);
        assert!(!client.is_in_txn());
        assert!(client.has_backend());
        assert_eq!(pool.stats().snapshot().active, 1);
        assert_eq!(pool.stats().snapshot().resets_total, 0);

        let second_id = client.begin_statement().expect("reuse").id;
        assert_eq!(first_id, second_id);

        client.release();
        assert!(!client.has_backend());
        let snap = pool.stats().snapshot();
        assert_eq!(snap.active, 0);
        assert_eq!(snap.idle, 1);
        assert_eq!(snap.resets_total, 1);
    }

    #[test]
    fn transaction_mode_returns_backend_on_commit_rollback_and_idle() {
        let pool = make_pool(PoolMode::Transaction, 1, 4, Duration::from_millis(200));
        let mut client = ClientPoolState::new(pool.clone());

        let _ = client.begin_statement().expect("stmt");
        client.on_sql_finished("BEGIN");
        assert!(client.is_in_txn());
        assert!(client.has_backend());

        // Savepoint rollback must not release the backend.
        client.on_sql_finished("ROLLBACK TO SAVEPOINT sp1");
        assert!(client.is_in_txn());
        assert!(client.has_backend());

        client.on_sql_finished("COMMIT;");
        assert!(!client.is_in_txn());
        assert!(!client.has_backend());
        assert_eq!(pool.stats().snapshot().resets_total, 1);

        let _ = client.begin_statement().expect("txn2");
        client.on_ready_for_query(TxnStatus::InTransaction);
        assert!(client.is_in_txn());
        assert!(client.has_backend());
        client.on_ready_for_query(TxnStatus::Idle);
        assert!(!client.is_in_txn());
        assert!(!client.has_backend());
        assert_eq!(pool.stats().snapshot().resets_total, 2);

        let b = client.begin_statement().expect("verify reset");
        assert_eq!(b.last_reset_sql, "DISCARD ALL");
        assert_eq!(b.resets, 2);
        client.release();
    }

    #[test]
    fn bounded_concurrency_and_waiter_timeout() {
        let pool = make_pool(PoolMode::Transaction, 2, 1, Duration::from_millis(80));
        let g1 = pool.acquire().expect("g1");
        let g2 = pool.acquire().expect("g2");
        assert_eq!(pool.stats().snapshot().active, 2);
        assert_eq!(pool.stats().snapshot().idle, 0);

        let p_wait = pool.clone();
        let waiting = Arc::new(AtomicBool::new(false));
        let waiting_flag = Arc::clone(&waiting);
        let waiter = thread::spawn(move || {
            waiting_flag.store(true, Ordering::Release);
            p_wait.acquire_timeout(Duration::from_millis(250))
        });

        while !waiting.load(Ordering::Acquire) || pool.stats().snapshot().waiters == 0 {
            thread::sleep(Duration::from_millis(2));
        }

        // Waiter queue limit is 1, so another waiter is rejected immediately.
        assert_eq!(
            pool.acquire_timeout(Duration::from_millis(100)).unwrap_err(),
            PoolError::TooManyWaiters { max_waiters: 1 }
        );

        // Release one backend; the waiter should acquire it.
        drop(g1);
        let g3 = waiter.join().expect("join waiter").expect("waiter acquires");
        drop(g3);
        drop(g2);

        let timeout_err = {
            let _a = pool.acquire().expect("a");
            let _b = pool.acquire().expect("b");
            pool.acquire_timeout(Duration::from_millis(30)).unwrap_err()
        };
        assert!(matches!(timeout_err, PoolError::Timeout { .. }));

        let snap = pool.stats().snapshot();
        assert_eq!(snap.active, 0);
        assert_eq!(snap.idle, 2);
        assert_eq!(snap.waiters, 0);
        assert_eq!(snap.acquires_total, 5);
        assert_eq!(snap.waits_total, 2);
        assert_eq!(snap.timeouts_total, 1);
        assert_eq!(snap.resets_total, 5);
    }

    #[test]
    fn panic_safe_raii_release_resets_and_returns_backend() {
        let pool = make_pool(PoolMode::Transaction, 1, 2, Duration::from_millis(200));
        let p = pool.clone();
        let result = thread::spawn(move || {
            let _guard = p.acquire().expect("acquire");
            panic!("simulated handler panic");
        })
        .join();
        assert!(result.is_err());

        let snap = pool.stats().snapshot();
        assert_eq!(snap.active, 0);
        assert_eq!(snap.idle, 1);
        assert_eq!(snap.resets_total, 1);

        let guard = pool.try_acquire().expect("backend still usable");
        assert_eq!(guard.resets, 1);
        assert_eq!(guard.last_reset_sql, "DISCARD ALL");
    }

    #[test]
    fn close_wakes_waiters_and_rejects_future_acquires() {
        let pool = make_pool(PoolMode::Session, 1, 2, Duration::from_millis(500));
        let guard = pool.acquire().expect("g");
        let p = pool.clone();
        let h = thread::spawn(move || p.acquire_timeout(Duration::from_secs(2)));
        while pool.stats().snapshot().waiters == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        pool.close();
        assert_eq!(h.join().expect("join").unwrap_err(), PoolError::Closed);
        drop(guard);
        assert_eq!(pool.acquire().unwrap_err(), PoolError::Closed);
        assert_eq!(pool.stats().snapshot().idle, 0);
    }
}
