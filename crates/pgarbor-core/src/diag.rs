//! Diagnostics rows for `pg_stat_activity`, `pg_locks`, `pg_blocking_pids` and branch session
//! listings (TXN-12). Lease CORE-15. pgarbor-catalog/exec turn these into virtual relation rows;
//! all times are unix milliseconds (exec converts to timestamptz).
//!
//! Column semantics follow PG18 (`contracts/reference/pg18/catalog_attributes.csv` lists the exact
//! columns): fields we cannot know are None (rendered NULL).
use crate::engine::Engine;
use crate::locks::table::LockTagInfo;
use crate::locks::{KeyWait, LockMode};
use crate::ssi::SireadHolder;
use crate::session::{BackendState, SessionShared};
use crate::types::SessionId;
use pgarbor_common::rowver::RowHeader;
use pgarbor_common::{Result, TxnId};
use std::collections::{BTreeSet, HashSet};
use std::ops::Bound;

/// `pg_authid` OID of the bootstrap superuser `postgres` (every v1 session runs as it).

/// Whether a session belongs to the viewer's branch (`None` = no filter, every branch).
fn in_scope(s: &SessionShared, branch_filter: Option<pgarbor_common::BranchId>) -> bool {
    branch_filter.is_none_or(|b| s.branch == b)
}

/// Current transaction of a session, read under its activity mutex (no clone of the query text).
fn current_txn(s: &SessionShared) -> Option<TxnId> {
    s.activity.lock().unwrap_or_else(|e| e.into_inner()).txn
}

/// `<pid>/<txn>` virtual transaction id; a session with no open transaction reports local id 0
/// (PG's `InvalidLocalTransactionId`), which is what session-level advisory locks show.
fn vxid_of(engine: &Engine, session: SessionId, txn: Option<TxnId>) -> String {
    // PG shows -1 for the backend of a prepared transaction.
    let number = engine.sessions().get(session).map_or(-1, |s| s.number);
    format!("{number}/{}", txn.map_or(0, |t| t.0))
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ActivityRow {
    pub datid: u32,
    pub datname: String,
    pub pid: i32,
    /// `ProcNumber` (`pg_stat_get_backend_idset`).
    #[serde(skip)]
    pub number: i32,
    /// Always None in v1 (no parallel workers).
    pub leader_pid: Option<i32>,
    /// Role OID of `usename` (10 for postgres; resolved by the caller when other roles exist).
    pub usesysid: u32,
    pub usename: String,
    pub application_name: String,
    pub client_addr: Option<String>,
    pub client_hostname: Option<String>,
    /// -1 for Unix-socket/embedded, like PG.
    pub client_port: Option<i32>,
    /// The address this session was reached on (None = embedded or Unix socket).
    pub server_addr: Option<String>,
    pub server_port: Option<i32>,
    pub backend_start_ms: u64,
    pub xact_start_us: Option<u64>,
    pub query_start_us: Option<u64>,
    pub state_change_ms: Option<u64>,
    pub wait_event_type: Option<String>,
    pub wait_event: Option<String>,
    /// `BackendState::as_pg_str`.
    pub state: Option<String>,
    pub backend_xid: Option<u64>,
    pub backend_xmin: Option<u64>,
    pub query_id: Option<i64>,
    pub query: String,
    /// `client backend`.
    pub backend_type: String,
    /// PGArbor extension column (not in pg_stat_activity; exposed by `pgarbor_stat_branch_sessions`).
    pub branch: String,
    /// Negotiated TLS parameters for `pg_stat_ssl`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssl: Option<crate::options::SslSessionInfo>,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LockRow {
    pub locktype: String,
    pub database: Option<u32>,
    pub relation: Option<u32>,
    /// Slot of the row version of a `tuple` row, which gives its page and tuple.
    pub slot: Option<u64>,
    pub virtualxid: Option<String>,
    pub transactionid: Option<u64>,
    pub classid: Option<u32>,
    pub objid: Option<u32>,
    pub objsubid: Option<i16>,
    /// `<pid>/<local txn id>` like PG's `3/45` (we use `<pid>/<txn id>`).
    pub virtualtransaction: Option<String>,
    pub pid: Option<i32>,
    pub mode: String,
    pub granted: bool,
    pub fastpath: bool,
    pub waitstart_ms: Option<u64>,
}

/// One row per registered session (`SessionRegistry::all`), visible to every session of the
/// engine (v1 has no privilege filtering; PG hides `query` of other users from non-superusers —
/// documented gap). wait_event_type/wait_event from `Activity::wait`; `backend_xid` from activity.
/// Rows for sessions of OTHER branches are included in `branch_sessions` but EXCLUDED from
/// `pg_stat_activity` (a branch is its own "cluster" from the client's point of view) — so this
/// function takes the viewing session's branch filter.
/// A COPY a session is running, for `pg_stat_progress_copy`.
#[derive(Clone, Debug)]
pub struct CopyRow {
    pub pid: i32,
    pub datid: pgarbor_common::Oid,
    pub datname: String,
    /// The role that logged in.
    pub usesysid: pgarbor_common::Oid,
    pub progress: crate::session::CopyProgress,
}

/// The COPY commands running in the sessions of `branch_filter` (all branches when `None`).
pub fn copy_rows(engine: &Engine, branch_filter: Option<pgarbor_common::BranchId>) -> Vec<CopyRow> {
    engine
        .sessions()
        .all()
        .into_iter()
        .filter(|s| in_scope(s, branch_filter))
        .filter_map(|s| {
            let progress = s.activity().copy?;
            Some(CopyRow { pid: s.id.0, datid: s.database_oid, datname: s.database_name.clone(), usesysid: s.authenticated_role, progress })
        })
        .collect()
}

pub fn activity_rows(engine: &Engine, branch_filter: Option<pgarbor_common::BranchId>) -> Result<Vec<ActivityRow>> {
    let mut rows = Vec::new();
    let key_waits = engine.locks().key_waits()?;
    // `all()` is sorted by pid already.
    for s in engine.sessions().all() {
        if !in_scope(&s, branch_filter) {
            continue;
        }
        let a = s.activity();
        let queued = key_waits
            .iter()
            .any(|w| w.session == s.id && !w.ahead.is_empty() && row_slot(engine, &s, &w.key).is_some());
        rows.push(ActivityRow {
            datid: s.database_oid,
            datname: s.database_name.clone(),
            pid: s.id.0,
            number: s.number,
            leader_pid: None,
            // The role that logged in, by OID: a new role of the same name is another role.
            usesysid: s.authenticated_role,
            usename: s.user.clone(),
            application_name: s.application_name.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            client_addr: s.client_addr.clone(),
            client_hostname: None,
            client_port: s.client_port,
            server_addr: s.server_addr.clone(),
            server_port: s.server_port,
            backend_start_ms: s.backend_start_ms,
            xact_start_us: a.xact_start_us,
            query_start_us: a.query_start_us,
            state_change_ms: Some(a.state_change_ms),
            wait_event_type: a.wait.map(|w| w.event_type.to_string()),
            wait_event: a.wait.map(|w| if queued { "tuple" } else { w.event }.to_string()),
            // A backend blocked on a lock is always executing a statement (PG reports `active`
            // for any waiting backend), so a wait overrides the idle/in-transaction state.
            state: Some(if a.wait.is_some() { BackendState::Active } else { a.state }.as_pg_str().to_string()),
            backend_xid: a.backend_xid.map(|x| x.0),
            backend_xmin: None,
            query_id: a.query_id,
            query: if s.autovacuum { s.autovacuum_task.lock().unwrap_or_else(|e| e.into_inner()).clone() } else { a.query },
            backend_type: if s.autovacuum { "autovacuum worker" } else { "client backend" }.to_string(),
            branch: s.branch_name(),
            ssl: s.ssl.clone(),
        });
    }
    Ok(rows)
}

/// Slot of the committed version of the row under `key`, which `session` waits for; `None` for the entry of a unique
/// index, where PG waits for the transaction that wrote it and locks no tuple.
fn row_slot(engine: &Engine, session: &SessionShared, key: &[u8]) -> Option<u64> {
    row_slot_in(engine, &session.branch, session.database_oid, key)
}

/// [`row_slot`] for a branch and database, without a session.
fn row_slot_in(engine: &Engine, branch: &pgarbor_common::BranchId, database: u32, key: &[u8]) -> Option<u64> {
    let rowid = u64::from_be_bytes(key.get(4..)?.try_into().ok()?);
    let head = engine.branch_head(branch, database).ok()?;
    let value = crate::txn::base_get(&head.tree, head.shared.as_ref(), key).ok()??;
    Some(RowHeader::split(rowid, &value).ok()?.0.slot)
}

/// A `pg_locks` row that names no object yet.
fn lock_row(engine: &Engine, locktype: &str, session: SessionId, txn: Option<TxnId>, mode: LockMode) -> Result<LockRow> {
    Ok(LockRow {
        locktype: locktype.to_string(),
        database: None,
        relation: None,
        slot: None,
        virtualxid: None,
        transactionid: None,
        classid: None,
        objid: None,
        objsubid: None,
        virtualtransaction: Some(vxid_of(engine, session, txn)),
        // NULL for a prepared transaction.
        pid: (session.0 > 0).then_some(session.0),
        mode: mode.pg_name()?.to_string(),
        granted: true,
        fastpath: false,
        waitstart_ms: None,
    })
}

/// `pg_locks` rows of the sessions in `branch_filter`:
/// * the lock table (`LockManager::snapshot`), one row for each session, object and mode, however often and in
///   whatever scope the session holds it: relation -> `relation`, advisory key -> `advisory` (classid, objid,
///   objsubid = key1, key2, field4), other objects -> `object`;
/// * for every session that waits for a row what PG shows there ([`key_wait_rows`]). Row locks that are held stand
///   on the rows themselves and are not shown;
/// * for every open transaction its `virtualxid`, and its `transactionid` once it has one.
pub fn lock_rows(
    engine: &Engine,
    branch_filter: Option<pgarbor_common::BranchId>,
    viewer: Option<SessionId>,
) -> Result<Vec<LockRow>> {
    let sessions = engine.sessions();
    let mut rows = Vec::new();

    let locks = engine.locks().snapshot_as(viewer)?;
    // PG moves the weak locks of a relation out of the fast path when a stronger one is asked for. A
    // relation is one of its branch: branches share oids.
    let branch_of = |session| sessions.get(session).map(|s| s.branch);
    let strong: HashSet<_> = locks
        .iter()
        .filter(|info| info.tag.locktype == "relation" && info.mode > LockMode::ShareUpdateExclusive)
        .map(|info| (branch_of(info.session), info.tag.database, info.tag.relation))
        .collect();
    let mut shown: HashSet<(SessionId, LockTagInfo, LockMode)> = HashSet::new();
    // LockInfo carries no branch, so the branch comes from the owning session (a lock's tag always belongs to its
    // session's branch).
    for info in locks {
        // The rows of a transaction's own `virtualxid` lock and of row locks are made below.
        let elsewhere = info.tag.locktype == "tuple" || info.granted && info.tag.locktype == "virtualxid";
        if elsewhere || info.granted && !shown.insert((info.session, info.tag.clone(), info.mode)) {
            continue;
        }
        let owner = sessions.get(info.session).or_else(|| engine.prepared.session(info.session));
        // A prepared transaction has no virtual transaction id of its own to lock.
        if info.session.0 < 0 && info.tag.locktype == "virtualxid" {
            continue;
        }
        if let Some(f) = branch_filter {
            match &owner {
                Some(s) if s.branch == f => {}
                _ => continue,
            }
        }
        let relation = info.tag.locktype == "relation";
        rows.push(LockRow {
            database: (info.tag.transaction.is_none() && info.tag.xid.is_none()).then_some(info.tag.database),
            transactionid: info.tag.xid,
            relation: info.tag.relation,
            virtualxid: info.tag.transaction.map(|(session, txn)| vxid_of(engine, session, Some(txn))),
            classid: info.tag.classid,
            objid: info.tag.objid,
            // PG stores objsubid as uint16 and reports it through int2: truncate like PG.
            objsubid: info.tag.objsubid.map(|v| v as i16),
            granted: info.granted,
            fastpath: relation
                && info.granted
                && info.mode < LockMode::ShareUpdateExclusive
                && !strong.contains(&(owner.as_ref().map(|s| s.branch), info.tag.database, info.tag.relation)),
            waitstart_ms: if info.granted { None } else { info.wait_start_unix_ms },
            ..lock_row(engine, info.tag.locktype, info.session, owner.as_deref().and_then(current_txn), info.mode)?
        });
    }

    for wait in engine.locks().key_waits()? {
        match sessions.get(wait.session) {
            Some(s) if in_scope(&s, branch_filter) => key_wait_rows(engine, &s, &wait, &mut rows)?,
            _ => {}
        }
    }

    // SIREAD locks of the serializable transactions the engine still retains.
    for holder in engine.ssi().siread_holders() {
        if branch_filter.is_none_or(|f| f == holder.scope.0) {
            siread_rows(engine, &holder, &mut rows);
        }
    }

    // PG holds both as ExclusiveLock for the transaction's lifetime.
    for s in engine.transaction_sessions() {
        if !in_scope(&s, branch_filter) {
            continue;
        }
        let a = s.activity();
        if a.txn.is_some() && s.id.0 > 0 {
            let row = lock_row(engine, "virtualxid", s.id, a.txn, LockMode::Exclusive)?;
            rows.push(LockRow { virtualxid: row.virtualtransaction.clone(), fastpath: true, ..row });
        }
        if let Some(xid) = a.backend_xid {
            let row = lock_row(engine, "transactionid", s.id, a.txn, LockMode::Exclusive)?;
            rows.push(LockRow { transactionid: Some(xid.0), ..row });
        }
    }

    // Stable sort: equal (pid, locktype) keep snapshot order.
    rows.sort_by(|x, y| (x.pid, x.locktype.as_str()).cmp(&(y.pid, y.locktype.as_str())));
    Ok(rows)
}

/// `pg_locks` rows (mode SIReadLock) of the SIREAD ranges of one serializable transaction. A range that is one row key
/// is a `tuple` lock on that row, as PG takes it for a row read by key; any other range is a `relation` lock of the
/// relation its keys belong to. PGArbor keeps no pages, so PG's page locks of index scans are not shown, and PG's
/// promotion of many tuple locks to a page or relation lock happens only for a relation scan. A relation lock of the
/// transaction replaces its tuple locks of that relation, as PG does not take a finer lock under a coarser one.
fn siread_rows(engine: &Engine, holder: &SireadHolder, rows: &mut Vec<LockRow>) {
    let (branch, database) = &holder.scope;
    let mut relations: BTreeSet<u32> = BTreeSet::new();
    let mut tuples: BTreeSet<(u32, u64)> = BTreeSet::new();
    for range in &holder.reads {
        let relid = match (&range.lo, &range.hi) {
            (Bound::Included(k) | Bound::Excluded(k), _) | (_, Bound::Included(k) | Bound::Excluded(k)) => {
                k.get(..4).and_then(|b| Some(u32::from_be_bytes(b.try_into().ok()?)))
            }
            _ => None,
        };
        let Some(relid) = relid else { continue };
        match (&range.lo, &range.hi) {
            (Bound::Included(lo), Bound::Included(hi)) if lo == hi => match row_slot_in(engine, branch, *database, lo) {
                Some(slot) => {
                    tuples.insert((relid, slot));
                }
                None => {
                    relations.insert(relid);
                }
            },
            _ => {
                relations.insert(relid);
            }
        }
    }
    let vxid = vxid_of(engine, holder.session, Some(holder.txn));
    // PG shows the pid of the backend only; a prepared transaction has none.
    let pid = (holder.session.0 > 0).then_some(holder.session.0);
    let row = |locktype: &str, relation: u32, slot: Option<u64>| LockRow {
        locktype: locktype.to_string(),
        database: Some(*database),
        relation: Some(relation),
        slot,
        virtualxid: None,
        transactionid: None,
        classid: None,
        objid: None,
        objsubid: None,
        virtualtransaction: Some(vxid.clone()),
        pid,
        mode: "SIReadLock".to_string(),
        granted: true,
        fastpath: false,
        waitstart_ms: None,
    };
    rows.extend(relations.iter().map(|relid| row("relation", *relid, None)));
    rows.extend(tuples.iter().filter(|(relid, _)| !relations.contains(relid)).map(|(relid, slot)| row("tuple", *relid, Some(*slot))));
}

/// The first session that waits for a row holds the lock of its tuple and waits for the transaction that has the
/// row; the ones behind it wait for the tuple.
fn key_wait_rows(engine: &Engine, s: &SessionShared, wait: &KeyWait, rows: &mut Vec<LockRow>) -> Result<()> {
    let txn = current_txn(s);
    let mut waits_for_tuple = false;
    if let Some(slot) = row_slot(engine, s, &wait.key) {
        waits_for_tuple = !wait.ahead.is_empty();
        rows.push(LockRow {
            database: Some(s.database_oid),
            relation: wait.key.get(..4).and_then(|relid| Some(u32::from_be_bytes(relid.try_into().ok()?))),
            slot: Some(slot),
            granted: !waits_for_tuple,
            waitstart_ms: waits_for_tuple.then_some(wait.since_unix_ms),
            ..lock_row(engine, "tuple", s.id, txn, wait.mode)?
        });
    }
    if !waits_for_tuple {
        let holder = wait.holders.first();
        let holder = holder.and_then(|id| engine.sessions().get(*id).or_else(|| engine.prepared.session(*id)));
        rows.push(LockRow {
            transactionid: holder.and_then(|h| h.activity().backend_xid).map(|xid| xid.0),
            granted: false,
            waitstart_ms: Some(wait.since_unix_ms),
            ..lock_row(engine, "transactionid", s.id, txn, LockMode::Share)?
        });
    }
    Ok(())
}

/// `pg_blocking_pids(pid)` → `LockManager::blocking_sessions` as i32 pids. A session that waits for a row waits for
/// those ahead of it, or else for the holders.
pub fn blocking_pids(engine: &Engine, pid: SessionId) -> Result<Vec<i32>> {
    if let Some(wait) = engine.locks().key_waits()?.into_iter().find(|w| w.session == pid) {
        let queued = !wait.ahead.is_empty()
            && engine.sessions().get(pid).is_some_and(|s| row_slot(engine, &s, &wait.key).is_some());
        let mut pids: Vec<i32> = if queued { wait.ahead } else { wait.holders }.into_iter().map(|s| s.0).collect();
        pids.sort_unstable();
        return Ok(pids);
    }
    // PG reports a prepared transaction that blocks as process 0, once.
    let mut pids: Vec<i32> = engine.locks().blocking_sessions(pid)?.into_iter().map(|s| s.0.max(0)).collect();
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

/// `pg_safe_snapshot_blocking_pids(pid)`: the sessions whose transactions keep `pid` from taking a safe
/// snapshot.
pub fn safe_snapshot_blocking_pids(engine: &Engine, pid: SessionId) -> Vec<i32> {
    let Some(waiter) = engine.sessions().get(pid).and_then(|s| s.activity().txn) else { return Vec::new() };
    let blockers = engine.ssi().safe_snapshot_blockers(waiter);
    let blocks = |s: &SessionShared| s.activity().txn.is_some_and(|t| blockers.contains(&t));
    engine.sessions().all().into_iter().filter(|s| blocks(s)).map(|s| s.id.0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locks::advisory::{self, AdvisoryKey, AdvisoryMode, AdvisoryScope};
    use crate::options::{EngineOptions, SessionRequest};
    use crate::types::TxnOptions;
    use pgarbor_common::BranchId;
    use pgarbor_storage::io::MemVfs;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn engine() -> Arc<Engine> {
        let opts = EngineOptions { vfs: Some(Arc::new(MemVfs::new())), ..EngineOptions::default() };
        Engine::create(Path::new("/diag.pga"), &opts).expect("create engine")
    }

    #[test]
    fn advisory_wait_is_visible_in_activity_locks_and_blocking() {
        let engine = engine();
        let holder = engine.attach_session(&SessionRequest::embedded("main")).expect("holder");
        let waiter = engine.attach_session(&SessionRequest::embedded("main")).expect("waiter");
        let holder_id = holder.id();
        let waiter_id = waiter.id();
        let waiter_shared = Arc::clone(waiter.shared());
        let key = AdvisoryKey::Single(42);

        let h_txn = engine.begin(&holder, &TxnOptions::default()).expect("begin holder");
        assert!(advisory::lock(&h_txn, key, AdvisoryMode::Exclusive, AdvisoryScope::Session, true).expect("hold"));

        let waiter_engine = Arc::clone(&engine);
        let handle = std::thread::spawn(move || -> Result<bool> {
            let mut w_txn = waiter_engine.begin(&waiter, &TxnOptions::default())?;
            w_txn.begin_statement()?;
            advisory::lock(&w_txn, key, AdvisoryMode::Exclusive, AdvisoryScope::Session, true)
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        while waiter_shared.activity().wait.is_none() {
            assert!(Instant::now() < deadline, "waiter never blocked");
            std::thread::sleep(Duration::from_millis(5));
        }

        let acts = activity_rows(&engine, Some(holder.branch())).expect("activity");
        let w = acts.iter().find(|r| r.pid == waiter_id.0).expect("waiter activity row");
        assert_eq!(w.wait_event_type.as_deref(), Some("Lock"));
        assert_eq!(w.wait_event.as_deref(), Some("advisory"));
        assert_eq!(w.state.as_deref(), Some("active"));
        assert_eq!(w.backend_type, "client backend");
        assert_eq!(w.usesysid, 10);

        let locks = lock_rows(&engine, None, None).expect("lock rows");
        let adv: Vec<&LockRow> = locks.iter().filter(|r| r.locktype == "advisory").collect();
        assert_eq!(adv.len(), 2);
        let granted: Vec<&&LockRow> = adv.iter().filter(|r| r.granted).collect();
        let waiting: Vec<&&LockRow> = adv.iter().filter(|r| !r.granted).collect();
        assert_eq!(granted.len(), 1);
        assert_eq!(waiting.len(), 1);
        assert_eq!(granted[0].pid, Some(holder_id.0));
        assert_eq!(waiting[0].pid, Some(waiter_id.0));
        assert!(waiting[0].waitstart_ms.is_some());
        for r in adv.iter() {
            assert_eq!(r.classid, Some(0));
            assert_eq!(r.objid, Some(42));
            assert_eq!(r.objsubid, Some(1));
            assert_eq!(r.mode, "ExclusiveLock");
        }

        assert_eq!(blocking_pids(&engine, waiter_id).expect("blocking"), vec![holder_id.0]);

        assert!(advisory::unlock(&h_txn, key, AdvisoryMode::Exclusive).expect("unlock").released);
        assert!(handle.join().expect("join").expect("waiter acquired"));
    }

    #[test]
    fn branch_filter_excludes_other_branches() {
        let engine = engine();
        let s = engine.attach_session(&SessionRequest::embedded("main")).expect("attach");
        let own = s.branch();
        assert_eq!(activity_rows(&engine, Some(own)).expect("own").len(), 1);
        assert_eq!(activity_rows(&engine, None).expect("all").len(), 1);
        let other = BranchId([0xee; 16]);
        assert!(activity_rows(&engine, Some(other)).expect("other").is_empty());
        assert!(lock_rows(&engine, Some(other), None).expect("other locks").is_empty());
    }
}
