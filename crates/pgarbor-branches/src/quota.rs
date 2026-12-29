//! Per-branch disk-delta quotas and idle TTL evaluation (Pillar 5).
//!
//! Pure policy evaluation plus a thread-safe [`BranchActivityTracker`] that works on
//! both native targets and `wasm32-unknown-unknown`.
use pgarbor_common::{PgError, SqlState};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Quota and idle-expiration policy applied across branches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuotaPolicy {
    /// Maximum exclusive bytes allowed per non-exempt branch (`None` = unlimited).
    pub max_delta_bytes: Option<u64>,
    /// Maximum time a non-protected, non-exempt branch may stay idle before expiring.
    pub idle_ttl: Option<Duration>,
    /// Branch names exempt from both disk-delta quotas and idle TTL expiration.
    pub exempt_branches: Vec<String>,
}

impl QuotaPolicy {
    /// Returns `true` if `branch` is listed as exempt from quota/TTL enforcement.
    pub fn is_exempt(&self, branch: &str) -> bool {
        self.exempt_branches.iter().any(|name| name == branch)
    }
}

/// Usage snapshot for one branch evaluated against a [`QuotaPolicy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchUsage {
    /// Branch name.
    pub name: String,
    /// Exclusive bytes retained by this branch (delta above shared parent pages).
    pub exclusive_bytes: u64,
    /// Timestamp (milliseconds since Unix epoch) of the branch's last observed activity.
    pub last_active_unix_ms: u64,
    /// Protected branches (e.g. default/main or pinned) are never expired by idle TTL.
    pub protected: bool,
}

/// Error returned when a branch exceeds its configured disk-delta quota (`53100`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaError {
    pub branch: String,
    pub exclusive_bytes: u64,
    pub max_delta_bytes: u64,
}

impl QuotaError {
    /// PostgreSQL SQLSTATE `53100` (`disk_full`).
    pub fn sqlstate(&self) -> SqlState {
        SqlState::DISK_FULL
    }

    /// Convert to a [`PgError`] with SQLSTATE `53100`.
    pub fn to_pg_error(&self) -> PgError {
        PgError::new(
            SqlState::DISK_FULL,
            format!(
                "branch \"{}\" exceeded disk-delta quota ({} bytes used, limit {} bytes)",
                self.branch, self.exclusive_bytes, self.max_delta_bytes
            ),
        )
        .with_hint("Delete unused data or raise the branch disk-delta quota.")
    }
}

impl fmt::Display for QuotaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: branch \"{}\" exceeded disk-delta quota ({} bytes > {} bytes)",
            SqlState::DISK_FULL.code(),
            self.branch,
            self.exclusive_bytes,
            self.max_delta_bytes
        )
    }
}

impl std::error::Error for QuotaError {}

/// Enforce `policy.max_delta_bytes` against `usage`.
///
/// Exempt branches always pass. Returns `Err(QuotaError)` (`53100`) when
/// `usage.exclusive_bytes > max_delta_bytes`.
pub fn check_quota(policy: &QuotaPolicy, usage: &BranchUsage) -> Result<(), QuotaError> {
    if policy.is_exempt(&usage.name) {
        return Ok(());
    }
    if let Some(limit) = policy.max_delta_bytes {
        if usage.exclusive_bytes > limit {
            return Err(QuotaError {
                branch: usage.name.clone(),
                exclusive_bytes: usage.exclusive_bytes,
                max_delta_bytes: limit,
            });
        }
    }
    Ok(())
}

/// Return the names of branches whose idle duration meets or exceeds `policy.idle_ttl`.
///
/// Protected branches (`usage.protected == true`) and exempt branches are never returned.
pub fn find_expired_idle(
    policy: &QuotaPolicy,
    usages: &[BranchUsage],
    now_unix_ms: u64,
) -> Vec<String> {
    let Some(ttl) = policy.idle_ttl else {
        return Vec::new();
    };
    let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
    let mut expired = Vec::new();
    for usage in usages {
        if usage.protected || policy.is_exempt(&usage.name) {
            continue;
        }
        let idle_ms = now_unix_ms.saturating_sub(usage.last_active_unix_ms);
        if idle_ms >= ttl_ms {
            expired.push(usage.name.clone());
        }
    }
    expired
}

/// Thread-safe map tracking each branch's last observed activity timestamp (Unix ms).
#[derive(Clone, Debug, Default)]
pub struct BranchActivityTracker {
    last_active: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl BranchActivityTracker {
    /// Create an empty activity tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record activity on `branch` at `now_unix_ms`.
    ///
    /// Keeps the maximum timestamp observed so out-of-order updates never move activity backward.
    pub fn touch(&self, branch: &str, now_unix_ms: u64) {
        let mut map = self.last_active.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(branch) {
            Some(ts) => {
                if now_unix_ms > *ts {
                    *ts = now_unix_ms;
                }
            }
            None => {
                map.insert(branch.to_string(), now_unix_ms);
            }
        }
    }

    /// Remove `branch` from the tracker, returning its last timestamp if present.
    pub fn remove(&self, branch: &str) -> Option<u64> {
        let mut map = self.last_active.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(branch)
    }

    /// Look up the last recorded activity timestamp for `branch`.
    pub fn last_active(&self, branch: &str) -> Option<u64> {
        let map = self.last_active.lock().unwrap_or_else(|e| e.into_inner());
        map.get(branch).copied()
    }

    /// Return a deterministic snapshot of all tracked branch timestamps.
    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        self.last_active.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(name: &str, exclusive_bytes: u64, last_active_unix_ms: u64, protected: bool) -> BranchUsage {
        BranchUsage {
            name: name.to_string(),
            exclusive_bytes,
            last_active_unix_ms,
            protected,
        }
    }

    #[test]
    fn quota_allow_deny_and_exempt() {
        let policy = QuotaPolicy {
            max_delta_bytes: Some(1024),
            idle_ttl: None,
            exempt_branches: vec!["main".to_string()],
        };

        assert!(check_quota(&policy, &usage("feat", 1024, 0, false)).is_ok());

        let err = check_quota(&policy, &usage("feat", 1025, 0, false)).unwrap_err();
        assert_eq!(err.sqlstate(), SqlState::DISK_FULL);
        assert_eq!(err.sqlstate().code(), "53100");
        assert!(err.to_string().contains("feat"));
        let pg = err.to_pg_error();
        assert_eq!(pg.sqlstate.code(), "53100");

        // Exempt branch passes even when over quota.
        assert!(check_quota(&policy, &usage("main", 99_999, 0, true)).is_ok());

        // Unlimited policy always allows.
        let unlimited = QuotaPolicy::default();
        assert!(check_quota(&unlimited, &usage("feat", u64::MAX, 0, false)).is_ok());
    }

    #[test]
    fn idle_ttl_expires_only_non_protected_non_exempt_branches() {
        let policy = QuotaPolicy {
            max_delta_bytes: None,
            idle_ttl: Some(Duration::from_secs(60)),
            exempt_branches: vec!["staging".to_string()],
        };
        let now = 100_000;
        let usages = vec![
            usage("main", 0, 1_000, true),       // protected -> never expires
            usage("staging", 0, 1_000, false),   // exempt -> never expires
            usage("fresh", 0, 40_001, false),    // idle 59_999 ms -> active
            usage("boundary", 0, 40_000, false), // idle 60_000 ms -> expired
            usage("stale", 0, 10_000, false),    // idle 90_000 ms -> expired
            usage("future", 0, 120_000, false),  // clock skew -> idle 0 ms -> active
        ];
        let expired = find_expired_idle(&policy, &usages, now);
        assert_eq!(expired, vec!["boundary".to_string(), "stale".to_string()]);

        // No TTL configured -> never expires anything.
        let no_ttl = QuotaPolicy::default();
        assert!(find_expired_idle(&no_ttl, &usages, now).is_empty());
    }

    #[test]
    fn tracker_touch_monotonic_remove_and_thread_safety() {
        let tracker = BranchActivityTracker::new();
        tracker.touch("feat", 500);
        tracker.touch("feat", 300); // older timestamp ignored
        assert_eq!(tracker.last_active("feat"), Some(500));

        let mut handles = Vec::new();
        for i in 0..8u64 {
            let t = tracker.clone();
            handles.push(std::thread::spawn(move || {
                let name = format!("b{i}");
                for step in 1..=25u64 {
                    t.touch(&name, i * 100 + step);
                }
            }));
        }
        for h in handles {
            h.join().expect("thread join");
        }

        let snap = tracker.snapshot();
        assert_eq!(snap.len(), 9);
        for i in 0..8u64 {
            assert_eq!(snap.get(&format!("b{i}")), Some(&(i * 100 + 25)));
        }

        assert_eq!(tracker.remove("feat"), Some(500));
        assert_eq!(tracker.last_active("feat"), None);
        assert_eq!(tracker.remove("feat"), None);
    }
}
