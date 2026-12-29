//! Process-global registry coordinating live backups with online hole-punch reclaim.

use crate::container::snapshot::Snapshot;
use pgarbor_common::DatabaseUuid;
use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex, OnceLock};

use super::{ActiveBackup, LSN_STEP, now_unix_ms};

#[derive(Default)]
struct BackupState {
    backups: Vec<(DatabaseUuid, ActiveBackup)>,
    active_punches: BTreeMap<[u8; 16], usize>,
}

fn backup_state() -> &'static (Mutex<BackupState>, Condvar) {
    static REG: OnceLock<(Mutex<BackupState>, Condvar)> = OnceLock::new();
    REG.get_or_init(|| (Mutex::new(BackupState::default()), Condvar::new()))
}

pub(crate) struct PunchGuard(DatabaseUuid);

impl Drop for PunchGuard {
    fn drop(&mut self) {
        let (mu, cv) = backup_state();
        let mut st = mu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = st.active_punches.get_mut(&self.0.0) {
            if *n <= 1 {
                st.active_punches.remove(&self.0.0);
                cv.notify_all();
            } else {
                *n -= 1;
            }
        }
    }
}

/// Reserve hole punching for `db_uuid`, refusing immediately if a backup is active for it.
/// Held across the `punch_hole` loop so `start_backup` cannot overlap with active punching.
pub(crate) fn try_begin_punch(db_uuid: DatabaseUuid) -> Option<PunchGuard> {
    let (mu, _cv) = backup_state();
    let mut st = mu.lock().unwrap_or_else(|e| e.into_inner());
    if st.backups.iter().any(|(id, _)| *id == db_uuid) {
        return None;
    }
    *st.active_punches.entry(db_uuid.0).or_insert(0) += 1;
    Some(PunchGuard(db_uuid))
}

/// Begin tracking a live backup (pauses reclaim until [`stop_backup`] is called).
/// Waits for any in-flight hole-punch loop on the same database UUID to finish.
pub fn start_backup(label: &str, snap: &Snapshot) -> ActiveBackup {
    let entry = ActiveBackup {
        label: label.to_string(),
        start_lsn: snap.commit_seq().0.saturating_mul(LSN_STEP),
        start_commit_seq: snap.commit_seq().0,
        started_unix_ms: now_unix_ms(),
    };
    let db_uuid = snap.db_uuid();
    let (mu, cv) = backup_state();
    let mut st = mu.lock().unwrap_or_else(|e| e.into_inner());
    while st.active_punches.contains_key(&db_uuid.0) {
        st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
    }
    st.backups.push((db_uuid, entry.clone()));
    entry
}

/// End a live backup previously started with [`start_backup`].
pub fn stop_backup(label: &str) -> Option<ActiveBackup> {
    let (mu, _cv) = backup_state();
    let mut st = mu.lock().unwrap_or_else(|e| e.into_inner());
    let pos = st.backups.iter().rposition(|(_, b)| b.label == label)?;
    Some(st.backups.remove(pos).1)
}

/// Whether at least one live backup is currently active (reclaim must pause while true).
pub fn is_backup_active() -> bool {
    !backup_state().0.lock().unwrap_or_else(|e| e.into_inner()).backups.is_empty()
}

/// Whether a live backup is active for `db_uuid` (keeps unrelated databases reclaimable).
#[cfg(test)]
pub(crate) fn is_backup_active_for(db_uuid: DatabaseUuid) -> bool {
    backup_state().0.lock().unwrap_or_else(|e| e.into_inner()).backups.iter().any(|(id, _)| *id == db_uuid)
}

pub(crate) struct ActiveBackupGuard(String);

impl ActiveBackupGuard {
    pub(crate) fn enter(prefix: &str, snap: &Snapshot) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let label = format!("__pgarbor_{prefix}_{id}");
        start_backup(&label, snap);
        Self(label)
    }
}

impl Drop for ActiveBackupGuard {
    fn drop(&mut self) {
        let _ = stop_backup(&self.0);
    }
}
