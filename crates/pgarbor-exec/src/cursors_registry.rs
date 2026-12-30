//! Per-session cursor registry, lifecycle management, and `Direction`, split from `cursors.rs`.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
    Absolute,
    Relative,
}

impl Direction {
    /// The direction and count of a SQL `FETCH`.
    pub fn of(written: pgarbor_sql::parser::cursor::Direction) -> (Direction, i64) {
        use pgarbor_sql::parser::cursor::Direction as Written;
        match written {
            Written::Scan(n) => (Direction::Forward, n),
            Written::Relative(n) => (Direction::Relative, n),
            Written::Absolute(n) => (Direction::Absolute, n),
        }
    }
}

thread_local! {
    pub(super) static REGISTRY: RefCell<HashMap<(SessionKey, String), Portal>> = RefCell::new(HashMap::new());
    /// The open savepoints (named) and exception blocks of each session.
    static LEVELS: RefCell<HashMap<SessionKey, Vec<Option<String>>>> = RefCell::new(HashMap::new());
    static UNNAMED: RefCell<HashMap<SessionKey, u32>> = RefCell::new(HashMap::new());
}

/// Drop the cursors of `session` that do not survive into transaction `txn_id`.
pub(super) fn prune(session: SessionKey, txn_id: u64) {
    discard(|(s, _), portal| *s == session && !portal.held && portal.txn_id != txn_id);
}

/// Take out the cursors that `gone` picks. What they still hold is let go afterwards, for that may use the registry.
fn discard(mut gone: impl FnMut(&(SessionKey, String), &mut Portal) -> bool) {
    // A session may be dropped as its thread ends, after the registry itself: then there is nothing left.
    let dropped = REGISTRY.try_with(|r| r.borrow_mut().extract_if(|key, portal| gone(key, portal)).collect::<Vec<_>>());
    drop(dropped);
}

/// Is cursor `name` open?
pub fn exists(session: SessionKey, txn_id: u64, name: &str) -> bool {
    prune(session, txn_id);
    REGISTRY.with(|r| r.borrow().contains_key(&(session, name.to_string())))
}

pub fn already_exists(name: &str) -> PgError {
    PgError::new(SqlState(*b"42P03"), format!("cursor \"{name}\" already exists"))
}

/// The same in the words of PL/pgSQL.
pub(crate) fn already_in_use(name: &str) -> PgError {
    PgError::new(SqlState(*b"42P03"), format!("cursor \"{name}\" already in use"))
}

/// Register a new cursor, and say which one it is (see [`drop_portal`]).
pub fn open(session: SessionKey, mut portal: Portal) -> Result<u64> {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    portal.serial = serial;
    prune(session, portal.txn_id);
    portal.level = LEVELS.with(|l| l.borrow().get(&session).map_or(0, Vec::len));
    REGISTRY.with(|r| {
        let mut registry = r.borrow_mut();
        let key = (session, portal.name.clone());
        if registry.contains_key(&key) {
            return Err(already_exists(&portal.name));
        }
        registry.insert(key, portal);
        Ok(serial)
    })
}

/// PG `PortalDefineQuery`: list cursor `name` while its query is opened, so that a command run by that query sees
/// it and cannot close it yet. [`complete`] puts the opened cursor in its place; [`drop_portal`] removes it after an
/// error. Returns the serial that identifies it.
pub(crate) fn reserve(session: SessionKey, txn_id: u64, name: &str) -> Result<u64> {
    let mut portal = Portal::new(name, Vec::new(), Source::rows(Vec::new()), false, txn_id);
    portal.setting_up = true;
    open(session, portal)
}

/// Replace the cursor that [`reserve`] made, keeping its serial and savepoint level.
pub(crate) fn complete(session: SessionKey, name: &str, serial: u64, mut portal: Portal) -> Result<()> {
    REGISTRY.with(|r| {
        let mut registry = r.borrow_mut();
        let key = (session, name.to_string());
        let level = match registry.get(&key) {
            Some(p) if p.serial == serial => p.level,
            _ => return Err(missing(name)),
        };
        portal.serial = serial;
        portal.level = level;
        registry.insert(key, portal);
        Ok(())
    })
}

/// Give cursor `name`, opened without a query, what it reads.
pub(crate) fn start(session: SessionKey, txn_id: u64, name: &str, columns: Vec<ColumnDesc>, source: Source) -> Result<()> {
    with_portal(session, txn_id, name, |p| {
        p.columns = columns;
        p.fill(source);
        Ok(())
    })
}

pub fn missing(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_CURSOR_NAME, format!("cursor \"{name}\" does not exist"))
}

/// Run `f` on cursor `name` (34000 when it does not exist).
pub fn with_portal<T>(session: SessionKey, txn_id: u64, name: &str, f: impl FnOnce(&mut Portal) -> Result<T>) -> Result<T> {
    prune(session, txn_id);
    REGISTRY.with(|r| {
        let mut m = r.borrow_mut();
        match m.get_mut(&(session, name.to_string())) {
            Some(p) => f(p),
            None => Err(missing(name)),
        }
    })
}

/// Why `portal` cannot be closed now (PG `PortalDrop`).
fn busy(portal: &Portal) -> Option<PgError> {
    let state = if portal.pinned {
        "pinned"
    } else if portal.setting_up {
        return Some(cursor_state(format!("cannot drop portal \"{}\" while it is being set up", portal.name)));
    } else if matches!(&*portal.source.borrow(), Source::Running) {
        "active"
    } else {
        return None;
    };
    Some(cursor_state(format!("cannot drop {state} portal \"{}\"", portal.name)))
}

/// Close cursor `name`.
pub fn close(session: SessionKey, txn_id: u64, name: &str) -> Result<()> {
    with_portal(session, txn_id, name, |p| busy(p).map_or(Ok(()), Err))?;
    end_loop(session, name);
    Ok(())
}

/// End the cursor `serial`, unless it has ended already.
pub(crate) fn drop_portal(session: SessionKey, name: &str, serial: u64) {
    let portal = REGISTRY.with(|r| {
        let mut registry = r.borrow_mut();
        let key = (session, name.to_string());
        let same = registry.get(&key).is_some_and(|p| p.serial == serial);
        same.then(|| registry.remove(&key)).flatten()
    });
    drop(portal);
}

/// Close the cursor of a loop that ends.
pub(crate) fn end_loop(session: SessionKey, name: &str) {
    let portal = REGISTRY.with(|r| r.borrow_mut().remove(&(session, name.to_string())));
    drop(portal);
}

/// `CLOSE ALL`. The one whose query runs the command stays (PG `PortalHashTableDeleteAll`).
pub fn close_all(session: SessionKey) -> Result<()> {
    let mut pinned = None;
    discard(|(s, _), portal| {
        if *s != session {
            return false;
        }
        if portal.pinned && pinned.is_none() {
            pinned = busy(portal);
        }
        busy(portal).is_none()
    });
    pinned.map_or(Ok(()), Err)
}

/// Close every cursor of a session that ends.
pub fn forget(session: SessionKey) {
    let _ = LEVELS.try_with(|l| l.borrow_mut().remove(&session));
    discard(|(s, _), _| *s == session);
}

/// Transaction end: only the cursors that are held stay open.
pub fn end_transaction(session: SessionKey) {
    let _ = LEVELS.try_with(|l| l.borrow_mut().remove(&session));
    discard(|(s, _), portal| {
        if *s == session {
            portal.level = 0;
        }
        *s == session && !portal.held
    });
}

/// `SAVEPOINT name`, or an exception block (without a name).
pub fn begin_level(session: SessionKey, name: Option<&str>) {
    LEVELS.with(|l| l.borrow_mut().entry(session).or_default().push(name.map(str::to_owned)));
}

/// The end of the innermost exception block.
pub fn end_block(session: SessionKey, failed: bool) {
    let level = LEVELS.with(|l| {
        let mut levels = l.borrow_mut();
        let open = levels.get_mut(&session)?;
        open.pop();
        Some(open.len())
    });
    if let Some(level) = level {
        leave_levels(session, level, failed);
    }
}

/// `RELEASE name`, or `ROLLBACK TO name`, which closes what was opened since and leaves the savepoint open.
pub fn end_savepoint(session: SessionKey, name: &str, rollback: bool) {
    let level = LEVELS.with(|l| {
        let mut levels = l.borrow_mut();
        let open = levels.get_mut(&session)?;
        let at = open.iter().rposition(|n| n.as_deref() == Some(name))?;
        open.truncate(at + usize::from(rollback));
        Some(at)
    });
    if let Some(level) = level {
        leave_levels(session, level, rollback);
    }
}

/// The cursors opened above `level` are closed, or belong to it from now on.
fn leave_levels(session: SessionKey, level: usize, close: bool) {
    discard(|(s, _), portal| {
        if *s != session || portal.level <= level {
            return false;
        }
        portal.level = level;
        close
    });
}

/// The `pg_cursors` rows of a session.
pub fn listed(session: SessionKey) -> Vec<CursorRow> {
    let row = |p: &Portal| CursorRow {
        name: p.name.clone(),
        statement: p.statement.clone(),
        is_holdable: p.holdable,
        is_binary: p.binary,
        is_scrollable: p.scroll,
        creation_time: p.creation_ts,
    };
    REGISTRY.with(|r| r.borrow().iter().filter(|((s, _), _)| *s == session).map(|(_, p)| row(p)).collect())
}

/// Active in-memory sort tuple buffers held by open cursors of `session`:
/// `(cursor_name, total_bytes, total_nblocks, free_bytes)`.
pub fn active_sort_memory(session: SessionKey) -> Vec<(String, u64, u64, u64)> {
    let mut out = Vec::new();
    REGISTRY.with(|r| {
        for (_, p) in r.borrow().iter().filter(|((s, _), _)| *s == session) {
            if let Ok(src) = p.source.try_borrow()
                && let Source::Query(q) = &*src {
                    let mut bufs = Vec::new();
                    q.stream.root.sort_memory(&mut bufs);
                    for (total, blocks, free) in bufs {
                        out.push((p.name.clone(), total, blocks, free));
                    }
                }
        }
    });
    out
}

/// Next `<unnamed portal N>` name of this session.
pub fn unnamed_name(session: SessionKey, txn_id: u64) -> String {
    loop {
        let n = UNNAMED.with(|u| {
            let mut m = u.borrow_mut();
            let e = m.entry(session).or_insert(0);
            *e += 1;
            *e
        });
        let name = format!("<unnamed portal {n}>");
        if !exists(session, txn_id, &name) {
            return name;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PID: SessionKey = 77;

    fn portal(name: &str, n: i32, scroll: bool) {
        end_loop(PID, name);
        let source = Source::rows((1..=n).map(|i| vec![Datum::Int4(i)]).collect());
        open(PID, Portal::new(name, Vec::new(), source, scroll, 1)).expect("open");
    }

    fn fetched(name: &str, dir: Direction, count: i64) -> Vec<i32> {
        let (rows, _) = fetch_kept(PID, 1, name, dir, count, true).expect("fetch");
        rows.iter().map(|r| r[0].as_i32().unwrap_or(-1)).collect()
    }

    #[test]
    fn forward_backward_and_absolute() {
        portal("s", 5, true);
        assert_eq!(fetched("s", Direction::Forward, 2), [1, 2]);
        assert_eq!(fetched("s", Direction::Backward, 1), [1]);
        assert_eq!(fetched("s", Direction::Absolute, -1), [5]);
        assert_eq!(fetched("s", Direction::Forward, 1), [0; 0]);
        assert_eq!(fetched("s", Direction::Backward, 1), [5]);
        assert_eq!(fetched("s", Direction::Relative, 0), [5]);
        assert_eq!(fetched("s", Direction::Absolute, 2), [2]);
        assert_eq!(fetched("s", Direction::Absolute, 4), [4]);
        assert_eq!(fetched("s", Direction::Backward, ALL), [3, 2, 1]);
        assert_eq!(fetched("s", Direction::Forward, ALL), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_cursor_that_was_misused_has_failed() {
        portal("n", 3, false);
        assert_eq!(fetched("n", Direction::Forward, 1), [1]);
        let error = |dir| fetch_kept(PID, 1, "n", dir, 1, true).expect_err("no rows").into_inner().message;
        assert_eq!(error(Direction::Backward), "cursor can only scan forward");
        assert_eq!(error(Direction::Forward), "portal \"n\" cannot be run");
    }

    #[test]
    fn move_counts() {
        portal("m", 3, true);
        let moved = |dir| fetch_kept(PID, 1, "m", dir, ALL, false).expect("move").1;
        assert_eq!((moved(Direction::Forward), moved(Direction::Backward)), (3, 3));
    }

    #[test]
    fn dml_returning_cursor_respects_masking_across_set_role() -> Result<()> {
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use pgarbor_plan::context::{PlanContext, PlanOptions};
        use pgarbor_plan::inline::FunctionInlining;
        use pgarbor_sql::binder::{BindContext, BindSession};

        let guc = crate::context::NoGuc;
        let services = crate::context::NoServices;
        let rng = std::cell::Cell::new(12345u128);
        let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut txn = crate::memtxn::MemTxn::new();
        txn.kv = kv;
        let se = crate::context::SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let session = cx.se.services.session_key();
        let txn_id = cx.txn.txn_id();

        let bind_plan = |cx: &mut ExecContext, sql: &str| -> Result<(pgarbor_sql::ir::BoundStatement, Option<Plan>)> {
            let raw = pgarbor_sql::parse_one(sql)?;
            let bctx = BindContext {
                env: &cx.se.env,
                session: BindSession { database: "postgres".to_string() },
                io_config: cx.se.io.clone(),
                statement_timestamp: cx.se.txn_ts,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx)?;
            let pctx = PlanContext {
                env: &cx.se.env,
                param_types: bound.param_types.clone(),
                param_values: None,
                options: PlanOptions::default(),
                rows_written: None,
                notices: Default::default(),
                functions: FunctionInlining::new(|| Ok(crate::spi::bind_context(cx, &cx.se.env, &[], false).into())),
            };
            let plan = pgarbor_plan::plan(&bound.statement, &pctx).ok();
            Ok((bound.statement, plan))
        };

        let (stmt, plan) = bind_plan(&mut cx, "CREATE TABLE ret_pii (id int, email text)")?;
        crate::execute::execute(&stmt, plan.as_ref(), &mut cx)?;
        let (stmt, plan) = bind_plan(&mut cx, "INSERT INTO ret_pii VALUES (1, 'alice@example.com')")?;
        crate::execute::execute(&stmt, plan.as_ref(), &mut cx)?;

        let mut reg = MaskRegistry::new();
        reg.register(
            MaskPolicy::new("public", "ret_pii", "email", MaskRule::Redact)
                .with_exempt_role("auditor"),
        );
        let set_role = |cx: &mut ExecContext, role: &str| {
            cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
                registry: reg.clone(),
                role: role.to_owned(),
                branch: "main".to_owned(),
                salt: b"salt".to_vec(),
            }));
        };

        let (_, ret_plan) = bind_plan(&mut cx, "UPDATE ret_pii SET id = id WHERE id = 1 RETURNING email")?;
        let ret_plan = ret_plan.expect("update returning plan");

        // 1. Exempt role materializes unmasked DML RETURNING cursor; masked role fetches redacted value.
        set_role(&mut cx, "auditor");
        let name_a = "c_ret_audit_exec";
        end_loop(session, name_a);
        open(session, Portal::new(name_a, ret_plan.output.clone(), Source::unstarted(&ret_plan, &cx), true, txn_id))?;
        let (rows, _) = fetch(&mut cx, name_a, Direction::Forward, 1, true)?;
        assert_eq!(rows, vec![vec![Datum::Text("alice@example.com".into())]]);
        set_role(&mut cx, "viewer");
        let (rows, _) = fetch(&mut cx, name_a, Direction::Absolute, 1, true)?;
        assert_eq!(rows, vec![vec![Datum::Text("[REDACTED]".into())]]);
        close(session, txn_id, name_a)?;

        // 2. Masked role materializes DML RETURNING cursor; exempt role and fetch_kept are refused (42501).
        set_role(&mut cx, "viewer");
        let name_v = "c_ret_view_exec";
        end_loop(session, name_v);
        open(session, Portal::new(name_v, ret_plan.output.clone(), Source::unstarted(&ret_plan, &cx), true, txn_id))?;
        let (rows, _) = fetch(&mut cx, name_v, Direction::Forward, 1, true)?;
        assert_eq!(rows, vec![vec![Datum::Text("[REDACTED]".into())]]);
        set_role(&mut cx, "auditor");
        let err = fetch(&mut cx, name_v, Direction::Absolute, 1, true).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        let err = fetch_kept(session, txn_id, name_v, Direction::Absolute, 1, true).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        close(session, txn_id, name_v)?;
        Ok(())
    }

    #[test]
    fn masking_error_restores_walk_to_match_portal_place() -> Result<()> {
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use pgarbor_plan::context::{PlanContext, PlanOptions};
        use pgarbor_plan::inline::FunctionInlining;
        use pgarbor_sql::binder::{BindContext, BindSession};

        let guc = crate::context::NoGuc;
        let services = crate::context::NoServices;
        let rng = std::cell::Cell::new(7u128);
        let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut txn = crate::memtxn::MemTxn::new();
        txn.kv = kv;
        let se = crate::context::SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let session = cx.se.services.session_key();
        let txn_id = cx.txn.txn_id();

        let bind_plan = |cx: &mut ExecContext, sql: &str| -> Result<(pgarbor_sql::ir::BoundStatement, Option<Plan>)> {
            let raw = pgarbor_sql::parse_one(sql)?;
            let bctx = BindContext {
                env: &cx.se.env,
                session: BindSession { database: "postgres".to_string() },
                io_config: cx.se.io.clone(),
                statement_timestamp: cx.se.txn_ts,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx)?;
            let pctx = PlanContext {
                env: &cx.se.env,
                param_types: bound.param_types.clone(),
                param_values: None,
                options: PlanOptions::default(),
                rows_written: None,
                notices: Default::default(),
                functions: FunctionInlining::new(|| Ok(crate::spi::bind_context(cx, &cx.se.env, &[], false).into())),
            };
            let plan = pgarbor_plan::plan(&bound.statement, &pctx).ok();
            Ok((bound.statement, plan))
        };

        let (stmt, plan) = bind_plan(&mut cx, "CREATE TABLE walk_sync (id int, email text)")?;
        crate::execute::execute(&stmt, plan.as_ref(), &mut cx)?;
        let (stmt, plan) = bind_plan(&mut cx, "INSERT INTO walk_sync VALUES (1, 'a@x'), (2, 'b@x')")?;
        crate::execute::execute(&stmt, plan.as_ref(), &mut cx)?;

        let (_, sel_plan) = bind_plan(&mut cx, "SELECT email FROM walk_sync ORDER BY id")?;
        let sel_plan = sel_plan.expect("select plan");
        let name = "c_walk_sync";
        end_loop(session, name);
        let mut p = Portal::new(
            name,
            sel_plan.output.clone(),
            Source::rows(vec![vec![Datum::Text("a@x".into())], vec![Datum::Text("b@x".into())]]),
            true,
            txn_id,
        );
        p.held = true;
        open(session, p)?;

        // SaltedHash with empty salt forces `apply_result_masking` to return Err.
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "walk_sync", "email", MaskRule::SaltedHash));
        cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
            registry: reg,
            role: "viewer".into(),
            branch: "main".into(),
            salt: Vec::new(),
        }));
        assert!(fetch(&mut cx, name, Direction::Forward, 1, true).is_err());

        // Clear masking and fetch 1 row: must still return the FIRST row ('a@x'), not 'b@x'.
        cx.stmt.masking = None;
        let (rows, n) = fetch(&mut cx, name, Direction::Forward, 1, true)?;
        assert_eq!(n, 1);
        assert_eq!(rows, vec![vec![Datum::Text("a@x".into())]]);
        close(session, txn_id, name)?;
        Ok(())
    }
}
