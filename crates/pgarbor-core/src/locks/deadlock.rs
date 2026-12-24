//! Wait-for graph and deadlock detection (TXN-10). Lease CORE-10.
//!
//! Called by `LockManager::acquire` with the table mutex held, after a waiter has slept
//! `deadlock_timeout`. Graph nodes are sessions. Edges (PG deadlock.c "hard" and "soft" edges):
//! - hard: waiter W on tag T → every OTHER session holding a granted mode on T that conflicts with
//!   W's requested mode;
//! - soft: W → every other session queued AHEAD of W on T whose requested mode conflicts with W's.
//!   For a row (`LockTag::Key`) these edges are hard too: the first waiter for a row holds PG's
//!   tuple lock, so those behind it wait for something it has.
//!
//! An internal session and the session it serves (`LockTable::serving`) are one node, named after
//! the served session: its statement cannot go on until the internal one does.
//!
//! A cycle through the checking session is a deadlock only when no order of the queues avoids it.
//! [`check`] looks for such an order: for a cycle with soft edges it demands, one edge at a time, that
//! the waiter comes before the one it waited behind, orders the queues so that every demand holds
//! ([`ordered`]) and searches again, now also from the sessions that were moved. A cycle of hard edges
//! alone, or demands that contradict each other, end that attempt.
use crate::error;
use crate::locks::mode::LockMode;
use crate::locks::table::{LockScope, LockTable};
use crate::locks::tag::LockTag;
use crate::types::SessionId;
use pgarbor_common::{PgError, Result, TxnId};
use std::collections::{BTreeMap, HashMap, HashSet};

/// The most demands one search makes at the same time (PG: one for each backend).
const MAX_DEMANDS: usize = 128;

// CONTRACT
/// "waiter waits for `mode` on `tag`; blocked by `blocker`".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitForEdge {
    pub waiter: SessionId,
    pub blocker: SessionId,
    pub tag: LockTag,
    pub mode: LockMode,
    /// The blocker's transaction, taken from the conflicting `Grant`'s (hard edge) or queued
    /// `Waiter`'s (soft edge) `LockScope::Transaction{txn, ..}`; None for Session-scope locks.
    /// (Do NOT use `LockTable::session_txn`, which only knows sessions that have waited.)
    pub blocker_txn: Option<TxnId>,
    /// The blocker only stands ahead in the queue: another order of the queue removes the edge.
    pub soft: bool,
}

/// New orders of queues: for each tag, the present positions of its waiters in their new order.
pub type QueueOrders = BTreeMap<LockTag, Vec<usize>>;

/// What [`check`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// No cycle passes through the session.
    Clear,
    /// These orders of the queues leave no cycle.
    Rearrange(QueueOrders),
    /// No order helps: the cycle, beginning with the session's own wait.
    Deadlock(Vec<WaitForEdge>),
}

fn scope_txn(scope: &LockScope) -> Option<TxnId> {
    match scope {
        LockScope::Transaction { txn, .. } => Some(*txn),
        LockScope::Session => None,
    }
}

/// The session `id` acts for: itself, unless it serves another session's statement.
pub fn process_of(table: &LockTable, mut id: SessionId) -> SessionId {
    // A chain of internal sessions is no longer than the map.
    for _ in 0..table.serving.len() {
        let Some(caller) = table.serving.get(&id) else { break };
        id = *caller;
    }
    id
}

/// Look for a deadlock that `session` is part of, and for the queue orders that avoid it (module docs).
pub fn check(table: &LockTable, session: SessionId) -> Result<Verdict> {
    let start = process_of(table, session);
    match avoid(table, start, &mut Vec::new())? {
        Some(orders) if orders.is_empty() => Ok(Verdict::Clear),
        Some(orders) => Ok(Verdict::Rearrange(orders)),
        None => {
            let cycle = find_cycle(&wait_for_edges(table, &QueueOrders::new())?, start)?;
            Ok(cycle.map_or(Verdict::Clear, Verdict::Deadlock))
        }
    }
}

/// Queue orders that satisfy `demands` (each edge's waiter goes before its blocker), and as many more as it
/// takes to leave no cycle; `None` when there are none.
fn avoid(table: &LockTable, start: SessionId, demands: &mut Vec<WaitForEdge>) -> Result<Option<QueueOrders>> {
    let mut orders = QueueOrders::new();
    for d in demands.iter() {
        if orders.contains_key(&d.tag) {
            continue;
        }
        let Some(entry) = table.entries.get(&d.tag) else { continue };
        let queue: Vec<SessionId> = entry.waiters.iter().map(|w| process_of(table, w.session)).collect();
        let before: Vec<(SessionId, SessionId)> =
            demands.iter().filter(|x| x.tag == d.tag).map(|x| (x.waiter, x.blocker)).collect();
        let Some(order) = ordered(&queue, &before) else { return Ok(None) };
        orders.insert(d.tag.clone(), order);
    }
    let edges = wait_for_edges(table, &orders)?;
    // A moved session can close a cycle that `start` is not part of, so those are searched from as well.
    let mut found = None;
    for from in demands.iter().flat_map(|d| [d.waiter, d.blocker]).chain([start]) {
        let Some(cycle) = find_cycle(&edges, from)? else { continue };
        if !cycle.iter().any(|e| e.soft) {
            return Ok(None);
        }
        found = Some(cycle);
    }
    let Some(cycle) = found else { return Ok(Some(orders)) };
    if demands.len() >= MAX_DEMANDS {
        return Ok(None);
    }
    // The edge farthest from the start of the search is tried first (PG order).
    for edge in cycle.into_iter().rev().filter(|e| e.soft) {
        demands.push(edge);
        let orders = avoid(table, start, demands)?;
        demands.pop();
        if orders.is_some() {
            return Ok(orders);
        }
    }
    Ok(None)
}

/// The positions of `queue` in an order where, for each pair of `before`, every entry of the first process
/// comes before those of the second; `None` when the pairs contradict each other. It is filled from the back
/// with the last entry that may go there, so that the queue changes as little as possible.
fn ordered(queue: &[SessionId], before: &[(SessionId, SessionId)]) -> Option<Vec<usize>> {
    let mut left: Vec<usize> = (0..queue.len()).collect();
    let mut order = Vec::with_capacity(queue.len());
    while !left.is_empty() {
        let free = |p: SessionId| !before.iter().any(|(a, b)| *a == p && left.iter().any(|i| queue[*i] == *b));
        let next = left.iter().rev().map(|i| queue[*i]).find(|p| free(*p))?;
        // The sessions of one process stay together.
        order.extend(left.iter().rev().filter(|i| queue[**i] == next));
        left.retain(|i| queue[*i] != next);
    }
    order.reverse();
    Some(order)
}

/// All edges of the table with its queues in `orders`, grouped by waiter: first those to the holders, then
/// those to the waiters ahead, front to back.
pub fn wait_for_edges(table: &LockTable, orders: &QueueOrders) -> Result<Vec<WaitForEdge>> {
    let mut out: Vec<(SessionId, WaitForEdge)> = Vec::new();
    for (tag, entry) in &table.entries {
        let present: Vec<usize>;
        let order = match orders.get(tag) {
            Some(o) => o,
            None => {
                present = (0..entry.waiters.len()).collect();
                &present
            }
        };
        let queue: Vec<_> = order.iter().filter_map(|i| entry.waiters.get(*i)).collect();
        for (i, w) in queue.iter().enumerate() {
            let waiter = process_of(table, w.session);
            let holders = entry.granted.iter().map(|g| (g.session, g.mode, &g.scope, false));
            let ahead = queue[..i].iter().map(|a| (a.session, a.mode, &a.scope, !w.mode.is_row_mode()));
            for (session, mode, scope, soft) in holders.chain(ahead) {
                let blocker = process_of(table, session);
                if blocker != waiter && w.mode.conflicts_with(mode)? {
                    let blocker_txn = scope_txn(scope);
                    let edge = WaitForEdge { waiter, blocker, tag: tag.clone(), mode: w.mode, blocker_txn, soft };
                    out.push((w.session, edge));
                }
            }
        }
    }
    // Stable: the edges of one session keep their order. A process's own wait goes before those of the
    // sessions that serve it.
    out.sort_by_key(|(session, e)| (e.waiter, *session != e.waiter, *session));
    Ok(out.into_iter().map(|(_, e)| e).collect())
}

/// Find a cycle through `start` by DFS over `edges` (iterative, visited set; graph size is bounded
/// by sessions). Returns the cycle's edges in order, beginning with an edge whose `waiter ==
/// start` and ending with an edge whose `blocker == start`; `None` if no cycle includes `start`.
/// Cycles not involving `start` are ignored (another waiter's check will find them).
pub fn find_cycle(edges: &[WaitForEdge], start: SessionId) -> Result<Option<Vec<WaitForEdge>>> {
    let mut adj: HashMap<SessionId, Vec<usize>> = HashMap::new();
    for (i, e) in edges.iter().enumerate() {
        adj.entry(e.waiter).or_default().push(i);
    }
    let mut visited: HashSet<SessionId> = HashSet::new();
    visited.insert(start);
    // Each frame: (node, next adjacency index). `path` holds the edge indices taken so far, so
    // path.len() == stack.len() - 1.
    let mut stack: Vec<(SessionId, usize)> = vec![(start, 0)];
    let mut path: Vec<usize> = Vec::new();
    while let Some(frame) = stack.last_mut() {
        let node = frame.0;
        let next = frame.1;
        frame.1 += 1;
        let out: &[usize] = adj.get(&node).map(|v| v.as_slice()).unwrap_or(&[]);
        if next >= out.len() {
            stack.pop();
            path.pop();
            continue;
        }
        let ei = out[next];
        let e = &edges[ei];
        if e.blocker == start {
            let mut cycle: Vec<WaitForEdge> = path.iter().map(|&p| edges[p].clone()).collect();
            cycle.push(e.clone());
            return Ok(Some(cycle));
        }
        if visited.insert(e.blocker) {
            path.push(ei);
            stack.push((e.blocker, 0));
        }
    }
    Ok(None)
}

/// Wait description used in the 40P01 detail (deadlock.c DeadLockReport, oracle-verified):
/// - Key tag with `blocker_txn = Some(x)` → `ShareLock on transaction <x>` (PG row-lock waits are
///   waits on the holder's transaction id);
/// - otherwise `<mode.pg_name()> on <tag.describe()>`, e.g.
///   `AccessExclusiveLock on relation 16384 of database 5`,
///   `ExclusiveLock on advisory lock [5,0,1,1]`.
pub fn describe_wait(edge: &WaitForEdge) -> Result<String> {
    if let (LockTag::Key { .. }, Some(txn)) = (&edge.tag, edge.blocker_txn) {
        return Ok(format!("ShareLock on transaction {}", txn.0));
    }
    Ok(format!("{} on {}", edge.mode.pg_name()?, edge.tag.describe()?))
}

/// Build the 40P01 error: detail lines `Process <waiter> waits for <describe_wait>; blocked by
/// process <blocker>.` joined by `\n`, in cycle order (oracle example:
/// `Process 315 waits for ShareLock on transaction 808; blocked by process 313.\nProcess 313 waits
/// for ShareLock on transaction 809; blocked by process 315.`).
pub fn deadlock_error(cycle: &[WaitForEdge]) -> Result<PgError> {
    let mut lines = Vec::with_capacity(cycle.len());
    for e in cycle {
        lines.push(format!("Process {} waits for {}; blocked by process {}.", e.waiter, describe_wait(e)?, e.blocker));
    }
    pgarbor_common::iocounts::note(|c| c.deadlocks += 1);
    Ok(error::deadlock_detected(lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locks::table::{Grant, LockEntry, WaitSlot, Waiter};
    use crate::types::SubXactId;
    use pgarbor_common::BranchId;
    use std::time::Instant;

    fn s(n: i32) -> SessionId {
        SessionId(n)
    }
    fn rel(r: u32) -> LockTag {
        LockTag::Relation { branch: BranchId([1; 16]), database: 5, relid: r }
    }
    fn key(k: u8) -> LockTag {
        LockTag::Key { branch: BranchId([1; 16]), database: 5, key: vec![0, 0, 0x40, 0, k] }
    }
    fn scope(t: u64) -> LockScope {
        LockScope::Transaction { txn: TxnId(t), subxact: SubXactId(0) }
    }
    fn grant(sess: i32, t: u64, mode: LockMode) -> Grant {
        Grant { session: s(sess), scope: scope(t), mode, count: 1, granted_unix_ms: 0 }
    }
    fn waiter(sess: i32, t: u64, mode: LockMode) -> Waiter {
        Waiter { session: s(sess), scope: scope(t), mode, slot: WaitSlot::new(), since: Instant::now(), since_unix_ms: 0 }
    }
    fn edge(w: i32, b: i32) -> WaitForEdge {
        WaitForEdge { waiter: s(w), blocker: s(b), tag: rel(16384), mode: LockMode::AccessExclusive, blocker_txn: None, soft: false }
    }

    #[test]
    fn two_cycle_from_table() {
        let mut t = LockTable::default();
        let mut e1 = LockEntry::default();
        e1.granted.push(grant(1, 100, LockMode::ForUpdate));
        e1.waiters.push_back(waiter(2, 200, LockMode::ForUpdate));
        let mut e2 = LockEntry::default();
        e2.granted.push(grant(2, 200, LockMode::ForUpdate));
        e2.waiters.push_back(waiter(1, 100, LockMode::ForUpdate));
        t.entries.insert(key(1), e1);
        t.entries.insert(key(2), e2);
        let edges = wait_for_edges(&t, &QueueOrders::new()).unwrap();
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[0].waiter, s(1));
        assert_eq!(edges[0].blocker, s(2));
        assert_eq!(edges[0].blocker_txn, Some(TxnId(200)));
        let cyc = find_cycle(&edges, s(1)).unwrap().unwrap();
        assert_eq!(cyc.len(), 2);
    }

    #[test]
    fn three_cycle() {
        let edges = vec![edge(1, 2), edge(2, 3), edge(3, 1)];
        let c = find_cycle(&edges, s(1)).unwrap().unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].waiter, s(1));
        assert_eq!(c[2].blocker, s(1));
    }

    #[test]
    fn cycle_not_through_start() {
        let edges = vec![edge(1, 2), edge(2, 3), edge(3, 2)];
        assert!(find_cycle(&edges, s(1)).unwrap().is_none());
        assert!(find_cycle(&edges, s(2)).unwrap().is_some());
    }

    #[test]
    fn soft_edge_cycle() {
        // s3's AccessShare queued behind s2's AccessExclusive: soft edge 3 -> 2.
        let mut t = LockTable::default();
        let mut e = LockEntry::default();
        e.granted.push(grant(1, 100, LockMode::AccessShare));
        e.waiters.push_back(waiter(2, 200, LockMode::AccessExclusive));
        e.waiters.push_back(waiter(3, 300, LockMode::AccessShare));
        t.entries.insert(rel(16384), e);
        let mut e2 = LockEntry::default();
        e2.granted.push(grant(3, 300, LockMode::AccessExclusive));
        e2.waiters.push_back(waiter(1, 100, LockMode::AccessShare));
        t.entries.insert(rel(16385), e2);
        let edges = wait_for_edges(&t, &QueueOrders::new()).unwrap();
        assert!(edges.iter().any(|e| e.waiter == s(3) && e.blocker == s(2)));
        // 1 -> 3 (hard on 16385), 3 -> 2 (soft), 2 -> 1 (hard)
        let c = find_cycle(&edges, s(1)).unwrap().unwrap();
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn describe() {
        let mut e = edge(1, 2);
        e.tag = key(1);
        e.mode = LockMode::ForUpdate;
        e.blocker_txn = Some(TxnId(808));
        assert_eq!(describe_wait(&e).unwrap(), "ShareLock on transaction 808");
        let r = edge(1, 2);
        assert_eq!(describe_wait(&r).unwrap(), "AccessExclusiveLock on relation 16384 of database 5");
    }

    #[test]
    fn report_two_lines() {
        let mut a = edge(315, 313);
        a.tag = key(1);
        a.mode = LockMode::ForUpdate;
        a.blocker_txn = Some(TxnId(808));
        let mut b = edge(313, 315);
        b.tag = key(2);
        b.mode = LockMode::ForUpdate;
        b.blocker_txn = Some(TxnId(809));
        let err = deadlock_error(&[a, b]).unwrap();
        let text = format!("{:?}", err);
        assert!(text.contains("Process 315 waits for ShareLock on transaction 808; blocked by process 313."));
        assert!(text.contains("Process 313 waits for ShareLock on transaction 809; blocked by process 315."));
    }
}
