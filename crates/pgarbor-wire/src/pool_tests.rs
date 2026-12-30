use super::*;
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
fn transaction_mode_returns_backend_on_ready_for_query_idle() {
    let pool = make_pool(PoolMode::Transaction, 1, 4, Duration::from_millis(200));
    let mut client = ClientPoolState::new(pool.clone());

    let _ = client.begin_statement().expect("txn1");
    client.on_ready_for_query(TxnStatus::InTransaction);
    assert!(client.is_in_txn());
    assert!(client.has_backend());

    client.on_ready_for_query(TxnStatus::Failed);
    assert!(client.is_in_txn());
    assert!(client.has_backend());

    client.on_ready_for_query(TxnStatus::Idle);
    assert!(!client.is_in_txn());
    assert!(!client.has_backend());
    assert_eq!(pool.stats().snapshot().resets_total, 1);

    let b = client.begin_statement().expect("verify reset");
    assert_eq!(b.last_reset_sql, "DISCARD ALL");
    assert_eq!(b.resets, 1);
    client.release();
    assert_eq!(pool.stats().snapshot().resets_total, 2);
}

#[test]
fn bounded_concurrency_and_waiter_timeout() {
    let pool = make_pool(PoolMode::Transaction, 2, 1, Duration::from_millis(80));
    let g1 = pool.acquire().expect("g1");
    let g2 = pool.acquire().expect("g2");
    assert_eq!(pool.stats().snapshot().active, 2);
    assert_eq!(pool.stats().snapshot().idle, 0);

    let p_wait = pool.clone();
    let waiter = thread::spawn(move || p_wait.acquire_timeout(Duration::from_secs(2)));
    assert!(pool.wait_for_waiters(1, Duration::from_secs(2)), "waiter registered");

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
fn panic_in_reset_fn_decrements_active_and_discards_backend() {
    let reset: ResetCallback<FakeBackend> = Arc::new(|_, _| panic!("reset boom"));
    let pool = ConnectionPool::new_with_reset(
        PoolConfig { mode: PoolMode::Session, max_backends: 1, max_waiters: 1, wait_timeout: Duration::from_millis(200), reset_sql: DEFAULT_RESET_SQL.into() },
        vec![FakeBackend { id: 0, resets: 0, last_reset_sql: String::new() }],
        Some(reset),
    ).expect("pool");
    let p = pool.clone();
    let res = thread::spawn(move || { let _g = p.acquire().expect("acq"); }).join();
    assert!(res.is_err());
    let snap = pool.stats().snapshot();
    assert_eq!(snap.active, 0);
    assert_eq!(snap.idle, 0);
    assert_eq!(snap.resets_total, 1);
}

#[test]
fn close_wakes_waiters_and_rejects_future_acquires() {
    let pool = make_pool(PoolMode::Session, 1, 2, Duration::from_millis(500));
    let guard = pool.acquire().expect("g");
    let p = pool.clone();
    let h = thread::spawn(move || p.acquire_timeout(Duration::from_secs(2)));
    assert!(pool.wait_for_waiters(1, Duration::from_secs(2)), "waiter registered");
    pool.close();
    assert_eq!(h.join().expect("join").unwrap_err(), PoolError::Closed);
    drop(guard);
    assert_eq!(pool.acquire().unwrap_err(), PoolError::Closed);
    assert_eq!(pool.stats().snapshot().idle, 0);
}

#[test]
fn fast_path_does_not_starve_parked_waiter() {
    let pool = ConnectionPool::new(
        PoolConfig {
            mode: PoolMode::Transaction,
            max_backends: 1,
            max_waiters: 4,
            wait_timeout: Duration::from_secs(2),
            reset_sql: DEFAULT_RESET_SQL.into(),
        },
        vec![PoolSlot { id: 0 }],
    )
    .expect("pool");
    let guard = pool.acquire().expect("hold slot");
    let p_wait = pool.clone();
    let waiter = thread::spawn(move || p_wait.acquire_timeout(Duration::from_secs(2)));
    assert!(pool.wait_for_waiters(1, Duration::from_secs(2)), "waiter registered");
    // Put a backend back while the waiter is still registered (hold lock to model the
    // wakeup race before the waiter re-acquires the mutex).
    {
        let mut state = pool.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active = 0;
        state.idle.push_back(PoolSlot { id: 0 });
        assert_eq!(state.waiters, 1);
        pool.sync_gauges(&state);
    }
    // Incoming try_acquire must not steal the idle slot ahead of the parked waiter.
    assert!(matches!(pool.try_acquire(), Err(PoolError::Timeout { .. })));
    pool.inner.cv.notify_one();
    let w_guard = waiter.join().expect("join waiter").expect("waiter gets slot");
    assert_eq!(w_guard.id, 0);
    drop(w_guard);
    let _ = std::mem::ManuallyDrop::new(guard);
}
