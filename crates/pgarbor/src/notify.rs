//! LISTEN / NOTIFY hub (PG: `commands/async.c`). Fully implemented, frozen (v1) - small enough that
//! no lease is needed.
//!
//! Semantics implemented:
//! * `LISTEN ch` / `UNLISTEN ch` / `UNLISTEN *` take effect when the issuing transaction COMMITS
//!   (kept in [`ListenState`] until then; dropped on abort, also of the subtransaction that issued it);
//! * `NOTIFY ch, 'payload'` / `pg_notify(ch, payload)` are queued per transaction (identical
//!   `(channel, payload)` pairs de-duplicated, order preserved) and delivered at COMMIT to every
//!   session listening on `ch` (including the sender), in commit order; dropped on abort;
//! * delivery = appending to the listener's mailbox; the session drains it with
//!   `Session::take_notifications` (the wire layer sends NotificationResponse); an optional waker
//!   callback registered by the wire layer is invoked on each delivery so an idle connection thread
//!   can wake up.
//! * channel names are identifiers (case folded by the binder); payload max 7999 bytes (PG:
//!   `payload string too long`, 22023).
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const DEFAULT_MAX_NOTIFY_QUEUE_PAGES: u64 = 1_048_576;
const DEFAULT_NOTIFY_BUFFERS: u64 = 16;
const MIN_NOTIFY_BUFFERS: u64 = 16;
const MAX_NOTIFY_BUFFERS: u64 = 131_072;
const NOTIFY_PAGE_SIZE: u64 = 8192;

use pgarbor_common::{PgError, Result, SqlState};

use crate::types::Notification;
use pgarbor_common::{BranchId, Oid};

/// Wake-up callback (`Send + Sync`).
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// What a notification may reach: sessions of the sender's branch and database.
pub type NotifyScope = (BranchId, Oid);

struct Mailbox {
    scope: NotifyScope,
    /// In the order of the LISTEN commands.
    channels: Vec<String>,
    queue: VecDeque<Notification>,
    waker: Option<Waker>,
}

/// Process-wide (per `Database`) notification hub.
pub struct NotifyHub {
    boxes: Mutex<HashMap<i32, Mailbox>>,
    /// True whenever at least one mailbox listens on at least one channel.
    has_listeners: AtomicBool,
    /// True whenever at least one mailbox has at least one queued notification.
    has_pending: AtomicBool,
    /// Configured `max_notify_queue_pages` Postmaster GUC (PG default `1_048_576`).
    max_queue_pages: AtomicU64,
    /// Configured `notify_buffers` Postmaster GUC in 8 KiB pages (PG default `16`, range `16..=131_072`).
    notify_buffers: AtomicU64,
}

impl Default for NotifyHub {
    fn default() -> Self {
        Self {
            boxes: Mutex::new(HashMap::new()),
            has_listeners: AtomicBool::new(false),
            has_pending: AtomicBool::new(false),
            max_queue_pages: AtomicU64::new(DEFAULT_MAX_NOTIFY_QUEUE_PAGES),
            notify_buffers: AtomicU64::new(DEFAULT_NOTIFY_BUFFERS),
        }
    }
}

impl std::fmt::Debug for NotifyHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NotifyHub")
    }
}

impl NotifyHub {
    pub fn new() -> NotifyHub {
        NotifyHub::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<i32, Mailbox>> {
        self.boxes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Create the mailbox of session `pid`.
    pub fn register(&self, pid: i32, scope: NotifyScope, waker: Option<Waker>) {
        self.lock().insert(pid, Mailbox { scope, channels: Vec::new(), queue: VecDeque::new(), waker });
    }

    /// Install/replace the wake-up callback of `pid`.
    pub fn set_waker(&self, pid: i32, waker: Option<Waker>) {
        if let Some(b) = self.lock().get_mut(&pid) {
            b.waker = waker;
        }
    }

    pub fn unregister(&self, pid: i32) {
        let mut g = self.lock();
        if let Some(removed) = g.remove(&pid) {
            if !removed.channels.is_empty() && !g.values().any(|b| !b.channels.is_empty()) {
                self.has_listeners.store(false, Ordering::Release);
            }
            if !removed.queue.is_empty() && !g.values().any(|b| !b.queue.is_empty()) {
                self.has_pending.store(false, Ordering::Release);
            }
        }
    }

    pub fn listen(&self, pid: i32, channel: &str) {
        let mut g = self.lock();
        if let Some(b) = g.get_mut(&pid)
            && !b.channels.iter().any(|c| c == channel) {
                b.channels.push(channel.to_string());
                self.has_listeners.store(true, Ordering::Release);
            }
    }

    /// `None` = `UNLISTEN *`.
    pub fn unlisten(&self, pid: i32, channel: Option<&str>) {
        let mut g = self.lock();
        let became_empty = match g.get_mut(&pid) {
            Some(b) => {
                match channel {
                    Some(c) => b.channels.retain(|listened| listened != c),
                    None => b.channels.clear(),
                }
                b.channels.is_empty()
            }
            None => false,
        };
        if became_empty && !g.values().any(|b| !b.channels.is_empty()) {
            self.has_listeners.store(false, Ordering::Release);
        }
    }

    /// Channels `pid` listens on, in the order of the LISTEN commands (`pg_listening_channels()`).
    pub fn listening(&self, pid: i32) -> Vec<String> {
        if !self.has_listeners.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.lock().get(&pid).map(|b| b.channels.clone()).unwrap_or_default()
    }

    /// Deliver a committed notification to every listener of `channel` in the sender's scope.
    pub fn post(&self, from_pid: i32, channel: &str, payload: &str) {
        if !self.has_listeners.load(Ordering::Acquire) {
            return;
        }
        let mut wake: Vec<Waker> = Vec::new();
        {
            let mut g = self.lock();
            let Some(scope) = g.get(&from_pid).map(|b| b.scope) else { return };
            let mut delivered = false;
            for b in g.values_mut() {
                if b.scope == scope && b.channels.iter().any(|c| c == channel) {
                    b.queue.push_back(Notification {
                        channel: channel.to_string(),
                        payload: payload.to_string(),
                        pid: from_pid,
                    });
                    delivered = true;
                    if let Some(w) = &b.waker {
                        wake.push(Arc::clone(w));
                    }
                }
            }
            if delivered {
                self.has_pending.store(true, Ordering::Release);
            }
        }
        for w in wake {
            w();
        }
    }

    /// Set `max_notify_queue_pages` (minimum `64`, PG default `1_048_576`).
    pub fn set_max_queue_pages(&self, pages: u64) {
        self.max_queue_pages.store(pages.max(64), Ordering::Release);
    }

    /// Current `max_notify_queue_pages` limit.
    pub fn max_queue_pages(&self) -> u64 {
        self.max_queue_pages.load(Ordering::Acquire)
    }

    /// Total notification queue capacity in bytes (`max_queue_pages * 8192`).
    pub fn queue_capacity_bytes(&self) -> u64 {
        self.max_queue_pages().saturating_mul(NOTIFY_PAGE_SIZE)
    }

    /// Set `notify_buffers` in 8 KiB pages (PG Postmaster GUC, default `16`, range `16..=131_072`).
    pub fn set_notify_buffers(&self, pages: u64) {
        self.notify_buffers.store(pages.clamp(MIN_NOTIFY_BUFFERS, MAX_NOTIFY_BUFFERS), Ordering::Release);
    }

    /// Current `notify_buffers` setting in 8 KiB pages.
    pub fn notify_buffers(&self) -> u64 {
        self.notify_buffers.load(Ordering::Acquire)
    }

    /// Total `notify_buffers` pool size in bytes.
    pub fn notify_buffer_bytes(&self) -> u64 {
        self.notify_buffers().saturating_mul(NOTIFY_PAGE_SIZE)
    }

    /// The part of PostgreSQL's notification queue in use: the whole pages the slowest listener has
    /// yet to read, divided by `max_notify_queue_pages`.
    pub fn queue_usage(&self) -> f64 {
        if !self.has_pending.load(Ordering::Acquire) {
            return 0.0;
        }
        let entry = |n: &Notification| (16 + n.channel.len() + n.payload.len() + 2).next_multiple_of(4);
        let backlog = self.lock().values().map(|b| b.queue.iter().map(entry).sum::<usize>()).max().unwrap_or(0);
        let max_pages = self.max_queue_pages.load(Ordering::Acquire).max(1);
        (backlog / NOTIFY_PAGE_SIZE as usize) as f64 / max_pages as f64
    }

    /// Drain `pid`'s mailbox.
    pub fn take(&self, pid: i32) -> Vec<Notification> {
        if !self.has_pending.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut g = self.lock();
        let out: Vec<Notification> = match g.get_mut(&pid) {
            Some(b) => b.queue.drain(..).collect(),
            None => Vec::new(),
        };
        if !out.is_empty() && !g.values().any(|b| !b.queue.is_empty()) {
            self.has_pending.store(false, Ordering::Release);
        }
        out
    }
}

/// A LISTEN-state change waiting for commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenOp {
    Listen(String),
    Unlisten(String),
    UnlistenAll,
}

/// Per-session pending LISTEN/NOTIFY work of the current transaction.
#[derive(Debug, Default)]
pub struct ListenState {
    pub ops: Vec<ListenOp>,
    pub notifies: Vec<(String, String)>,
    /// A LISTEN of this session has taken effect (PG `unlistenExitRegistered`).
    listened: bool,
    /// The open subtransactions, outermost first.
    levels: Vec<Level>,
}

/// An open subtransaction, and how much was queued when it started.
#[derive(Debug)]
struct Level {
    /// The savepoint, `None` for an internal subtransaction.
    savepoint: Option<String>,
    ops: usize,
    notifies: usize,
}

/// Maximum NOTIFY payload length in bytes (PG `NOTIFY_PAYLOAD_MAX_LENGTH` - 1).
pub const MAX_PAYLOAD: usize = 7999;

impl ListenState {
    /// Queue a NOTIFY (de-duplicated). Payload too long -> 22023 `payload string too long`; empty
    /// channel -> 22023 `channel name cannot be empty`.
    pub fn queue_notify(&mut self, channel: &str, payload: &str) -> Result<()> {
        if channel.is_empty() {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "channel name cannot be empty"));
        }
        if payload.len() > MAX_PAYLOAD {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "payload string too long"));
        }
        let item = (channel.to_string(), payload.to_string());
        if !self.notifies.contains(&item) {
            self.notifies.push(item);
        }
        Ok(())
    }

    pub fn queue_op(&mut self, op: ListenOp) {
        self.ops.push(op);
    }

    /// A subtransaction starts: a savepoint, or an internal one (`None`).
    pub fn begin_level(&mut self, savepoint: Option<&str>) {
        let (ops, notifies) = (self.ops.len(), self.notifies.len());
        self.levels.push(Level { savepoint: savepoint.map(str::to_string), ops, notifies });
    }

    fn innermost(&self, savepoint: Option<&str>) -> Option<usize> {
        self.levels.iter().rposition(|l| l.savepoint.as_deref() == savepoint)
    }

    /// The innermost subtransaction of that name ended: what it queued belongs to the enclosing one.
    pub fn release_level(&mut self, savepoint: Option<&str>) {
        if let Some(i) = self.innermost(savepoint) {
            self.levels.truncate(i);
        }
    }

    /// The innermost subtransaction of that name was rolled back, with everything queued since it
    /// started. It stays open, as after `ROLLBACK TO`.
    pub fn rollback_level(&mut self, savepoint: Option<&str>) {
        if let Some(i) = self.innermost(savepoint) {
            self.ops.truncate(self.levels[i].ops);
            self.notifies.truncate(self.levels[i].notifies);
            self.levels.truncate(i + 1);
        }
    }

    /// Apply at commit: LISTEN changes first (PG applies them in `PreCommit_Notify`), then deliver
    /// the queued notifications.
    pub fn at_commit(&mut self, hub: &NotifyHub, pid: i32) {
        self.levels.clear();
        if self.ops.is_empty() && self.notifies.is_empty() {
            return;
        }
        if self.ops.is_empty() && !hub.has_listeners.load(Ordering::Acquire) {
            self.notifies.clear();
            return;
        }
        for op in self.ops.drain(..) {
            match op {
                ListenOp::Listen(c) => {
                    self.listened = true;
                    hub.listen(pid, &c);
                }
                ListenOp::Unlisten(c) => hub.unlisten(pid, Some(&c)),
                ListenOp::UnlistenAll => hub.unlisten(pid, None),
            }
        }
        for (c, p) in self.notifies.drain(..) {
            hub.post(pid, &c, &p);
        }
    }

    /// The lengths of channel and payload of the notifications the transaction will send.
    pub fn notify_lengths(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.notifies.iter().map(|(c, p)| (c.len(), p.len()))
    }

    /// Whether `PREPARE TRANSACTION` has to refuse. An UNLISTEN of a session that never listened is
    /// nothing (PG `Async_Unlisten`).
    pub fn blocks_prepare(&self) -> bool {
        !self.notifies.is_empty() || self.ops.iter().any(|op| self.listened || matches!(op, ListenOp::Listen(_)))
    }

    /// Drop everything at abort.
    pub fn at_abort(&mut self) {
        self.levels.clear();
        self.ops.clear();
        self.notifies.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deliver_at_commit_only() {
        let hub = NotifyHub::new();
        hub.register(1, (BranchId([1; 16]), 5), None);
        hub.register(2, (BranchId([1; 16]), 5), None);
        let mut st = ListenState::default();
        st.queue_op(ListenOp::Listen("ch".into()));
        st.queue_notify("ch", "hi").unwrap();
        st.queue_notify("ch", "hi").unwrap();
        assert!(hub.take(1).is_empty());
        st.at_commit(&hub, 1);
        let got = hub.take(1);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].payload, "hi");
        assert!(hub.take(2).is_empty());
    }

    #[test]
    fn a_rolled_back_subtransaction_takes_its_work_along() {
        let hub = NotifyHub::new();
        hub.register(1, (BranchId([0; 16]), 5), None);
        let mut st = ListenState::default();
        st.queue_op(ListenOp::Listen("a".into()));
        st.queue_notify("a", "1").expect("notify");
        st.begin_level(Some("s"));
        st.queue_notify("a", "2").expect("notify");
        st.begin_level(None);
        st.queue_notify("a", "3").expect("notify");
        st.release_level(None);
        st.queue_op(ListenOp::UnlistenAll);
        st.rollback_level(Some("s"));
        // The savepoint is still there.
        st.queue_notify("a", "4").expect("notify");
        st.rollback_level(Some("s"));
        st.queue_notify("a", "5").expect("notify");
        st.at_commit(&hub, 1);
        let got: Vec<String> = hub.take(1).into_iter().map(|n| n.payload).collect();
        assert_eq!(got, ["1", "5"]);
        assert_eq!(hub.listening(1), ["a"]);
    }

    #[test]
    fn payload_limits() {
        let mut st = ListenState::default();
        assert!(st.queue_notify("", "x").is_err());
        assert!(st.queue_notify("c", &"x".repeat(8000)).is_err());
    }

    #[test]
    fn fast_path_flags_track_listeners_and_pending() {
        let hub = NotifyHub::new();
        let scope = (BranchId([9; 16]), 5);
        hub.register(1, scope, None);
        hub.register(2, scope, None);
        assert!(!hub.has_listeners.load(Ordering::Acquire));
        assert!(!hub.has_pending.load(Ordering::Acquire));
        assert!(hub.take(1).is_empty());
        assert!(hub.listening(1).is_empty());
        assert_eq!(hub.queue_usage(), 0.0);

        let mut st = ListenState::default();
        st.queue_notify("ch", "dropped").unwrap();
        st.at_commit(&hub, 1);
        assert!(!hub.has_pending.load(Ordering::Acquire));

        hub.listen(1, "ch");
        hub.listen(2, "ch");
        assert!(hub.has_listeners.load(Ordering::Acquire));
        hub.post(1, "ch", "hello");
        assert!(hub.has_pending.load(Ordering::Acquire));
        assert_eq!(hub.take(1).len(), 1);
        assert!(hub.has_pending.load(Ordering::Acquire));
        hub.unregister(2);
        assert!(!hub.has_pending.load(Ordering::Acquire));
        assert!(hub.has_listeners.load(Ordering::Acquire));
        hub.unlisten(1, None);
        assert!(!hub.has_listeners.load(Ordering::Acquire));
    }

    #[test]
    fn max_queue_pages_controls_capacity_and_usage() {
        let hub = NotifyHub::new();
        assert_eq!(hub.max_queue_pages(), 1_048_576);
        assert_eq!(hub.queue_capacity_bytes(), 1_048_576 * 8192);

        hub.set_max_queue_pages(10);
        assert_eq!(hub.max_queue_pages(), 64);
        assert_eq!(hub.queue_capacity_bytes(), 64 * 8192);

        hub.register(1, (BranchId([3; 16]), 5), None);
        hub.listen(1, "q");
        let payload = "p".repeat(7999);
        // Each entry is ceil((16 + 1 + 7999 + 2)/4)*4 = 8020 bytes => 3 entries = 24060 bytes = 2 pages.
        hub.post(1, "q", &payload);
        hub.post(1, "q", &payload);
        hub.post(1, "q", &payload);
        assert!((hub.queue_usage() - (2.0 / 64.0)).abs() < 1e-12);

        hub.set_max_queue_pages(128);
        assert!((hub.queue_usage() - (2.0 / 128.0)).abs() < 1e-12);
    }

    #[test]
    fn notify_buffers_clamps_and_reports_bytes() {
        let hub = NotifyHub::new();
        assert_eq!(hub.notify_buffers(), 16);
        assert_eq!(hub.notify_buffer_bytes(), 16 * 8192);
        hub.set_notify_buffers(2);
        assert_eq!(hub.notify_buffers(), 16);
        hub.set_notify_buffers(48);
        assert_eq!(hub.notify_buffers(), 48);
        assert_eq!(hub.notify_buffer_bytes(), 48 * 8192);
        hub.set_notify_buffers(500_000);
        assert_eq!(hub.notify_buffers(), 131_072);
    }
}
