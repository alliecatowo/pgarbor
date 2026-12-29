//! Typed reads/writes of the branch directory over the `KvRead`/`KvWrite` traits.
//! Lease BR-02. Trivial items are implemented.
//!
//! `dir` is the directory tree as a key/value view: `Snapshot::directory()` (read),
//! `WriteTxn::tree(w.directory_root())` (write, a `TreeWriter`), or `MemKv` in tests.
//! Callers that need a consistent view across several reads must use ONE view (one storage
//! snapshot or one write txn); these helpers never open snapshots themselves.
//!
//! Consistency checks performed by readers (all XX001 via `error::directory_corrupt`):
//! - an `N` value that is not 16 bytes → "name entry \"<name>\" has a malformed id";
//! - an `N` entry whose `B` record is missing → "name \"<name>\" points to missing branch <id>";
//! - an `N` entry whose record is Deleted or whose `record.name != name` →
//!   "name \"<name>\" points to branch <id> named \"<record name>\"" / "... to deleted branch <id>";
//! - a `B` key whose record's `id` differs from the key → "branch record <key id> has id <id>".
use crate::error;
use crate::keys::{self, DirKey};
use crate::meta::{self, ExportOrigin, DIRECTORY_FORMAT_VERSION};
use crate::options::BranchRef;
use crate::record::BranchRecord;
use pgarbor_common::{BranchId, KvRead, KvWrite, PgError, Result};
use std::ops::Bound;

// CONTRACT
/// State of a directory as found on open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectoryStatus {
    /// No keys at all: a freshly created container (or a create interrupted before the first
    /// branch commit). Writable opens initialize it.
    Empty,
    /// `Mformat` present and equal to `DIRECTORY_FORMAT_VERSION`.
    Ready,
}

/// Inspect the directory format.
/// - no keys at all → `Empty`;
/// - `Mformat` missing but other keys present → XX001 "missing format marker";
/// - `Mformat` != `DIRECTORY_FORMAT_VERSION` → `error::unsupported_directory_format(v)`;
/// - else `Ready`.
pub fn check_format(dir: &dyn KvRead) -> Result<DirectoryStatus> {
    {
        let mut it = dir.scan(Bound::Unbounded, Bound::Unbounded)?;
        match it.next() {
            None => return Ok(DirectoryStatus::Empty),
            Some(Err(e)) => return Err(e),
            Some(Ok(_)) => {}
        }
    }
    let value = dir
        .get(&keys::meta_key(meta::META_FORMAT))?
        .ok_or_else(|| error::directory_corrupt("missing format marker"))?;
    let version = meta::decode_format(&value)?;
    if version != DIRECTORY_FORMAT_VERSION {
        return Err(error::unsupported_directory_format(version));
    }
    Ok(DirectoryStatus::Ready)
}

/// Record stored under `B`+id (any state), decoded with `BranchRecord::decode`; `Ok(None)` when absent.
/// Also enforces the key/id consistency check.
pub fn load_record(dir: &dyn KvRead, id: &BranchId) -> Result<Option<BranchRecord>> {
    let Some(bytes) = dir.get(&keys::branch_key(id))? else {
        return Ok(None);
    };
    let rec = BranchRecord::decode(&bytes)?;
    if rec.id != *id {
        return Err(error::directory_corrupt(format!("branch record {id} has id {}", rec.id)));
    }
    Ok(Some(rec))
}

/// Id stored under `N`+name; `Ok(None)` when absent. Malformed value → XX001.
pub fn lookup_name(dir: &dyn KvRead, name: &str) -> Result<Option<BranchId>> {
    let Some(value) = dir.get(&keys::name_key(name))? else {
        return Ok(None);
    };
    match keys::decode_id_value(&value) {
        Some(id) => Ok(Some(id)),
        None => Err(error::directory_corrupt(format!("name entry \"{name}\" has a malformed id"))),
    }
}

/// Resolve a name through the `N` index to an active record, applying the consistency checks.
fn resolve_name(dir: &dyn KvRead, name: &str) -> Result<BranchRecord> {
    let id = lookup_name(dir, name)?.ok_or_else(|| error::branch_not_found(name))?;
    let rec = load_record(dir, &id)?.ok_or_else(|| {
        error::directory_corrupt(format!("name \"{name}\" points to missing branch {id}"))
    })?;
    if !rec.is_active() {
        return Err(error::directory_corrupt(format!("name \"{name}\" points to deleted branch {id}")));
    }
    if rec.name != name {
        return Err(error::directory_corrupt(format!(
            "name \"{name}\" points to branch {id} named \"{}\"",
            rec.name
        )));
    }
    Ok(rec)
}

/// Resolve to an ACTIVE branch record.
/// - `Name(n)`: `N` lookup (absent → `error::branch_not_found(n)`), then `load_record` with the
///   consistency checks above.
/// - `Id(id)`: `load_record` (absent → `error::branch_id_not_found(id)`; Deleted →
///   `error::branch_deleted(record.name, id)`).
pub fn resolve(dir: &dyn KvRead, branch: &BranchRef) -> Result<BranchRecord> {
    match branch {
        BranchRef::Name(n) => resolve_name(dir, n),
        BranchRef::Id(id) => {
            let rec = load_record(dir, id)?.ok_or_else(|| error::branch_id_not_found(id))?;
            if !rec.is_active() {
                return Err(error::branch_deleted(&rec.name, id));
            }
            Ok(rec)
        }
    }
}

/// Like [`resolve`] but also returns Deleted records for `Id` refs (used by restore/purge/handles).
/// `Name` refs still only see active branches.
pub fn resolve_any_state(dir: &dyn KvRead, branch: &BranchRef) -> Result<BranchRecord> {
    match branch {
        BranchRef::Name(n) => resolve_name(dir, n),
        BranchRef::Id(id) => load_record(dir, id)?.ok_or_else(|| error::branch_id_not_found(id)),
    }
}

/// All branch records (scan of the `B` prefix), sorted by `(name, id)` ascending (bytewise name).
/// `include_deleted = false` filters to Active. Every `B` value is decoded (corruption surfaces).
pub fn list(dir: &dyn KvRead, include_deleted: bool) -> Result<Vec<BranchRecord>> {
    let mut out = Vec::new();
    for item in dir.scan_prefix(&[keys::BRANCH_PREFIX])? {
        let (key, value) = item?;
        let key_id = match keys::classify(&key) {
            DirKey::Branch(id) => id,
            _ => return Err(error::directory_corrupt("malformed branch record key")),
        };
        let rec = BranchRecord::decode(&value)?;
        if rec.id != key_id {
            return Err(error::directory_corrupt(format!("branch record {key_id} has id {}", rec.id)));
        }
        if include_deleted || rec.is_active() {
            out.push(rec);
        }
    }
    out.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// Id under `Mdefault_branch`, if set (`meta::decode_default_branch`).
pub fn default_branch(dir: &dyn KvRead) -> Result<Option<BranchId>> {
    match dir.get(&keys::meta_key(meta::META_DEFAULT_BRANCH))? {
        Some(value) => meta::decode_default_branch(&value).map(Some),
        None => Ok(None),
    }
}

/// The `ALTER SYSTEM` settings under `Mauto_conf`.
pub fn auto_conf(dir: &dyn KvRead) -> Result<Vec<(String, String)>> {
    match dir.get(&keys::meta_key(meta::META_AUTO_CONF))? {
        Some(value) => serde_json::from_slice(&value).map_err(|_| crate::error::directory_corrupt("bad server settings")),
        None => Ok(Vec::new()),
    }
}

/// Write `Mauto_conf`.
pub fn store_auto_conf(dir: &mut dyn KvWrite, settings: &[(String, String)]) -> Result<()> {
    let bytes = serde_json::to_vec(settings).map_err(|_| PgError::internal("cannot encode server settings"))?;
    dir.put(&keys::meta_key(meta::META_AUTO_CONF), &bytes)
}

/// How far the replication origins have come: `(roident, remote_lsn, local_lsn)`, under `Mreplorigin`.
pub fn replication_progress(dir: &dyn KvRead) -> Result<Vec<(u32, u64, u64)>> {
    match dir.get(&keys::meta_key(META_REPLICATION_PROGRESS))? {
        Some(value) => serde_json::from_slice(&value).map_err(|_| crate::error::directory_corrupt("bad replication progress")),
        None => Ok(Vec::new()),
    }
}

/// Write `Mreplorigin`.
pub fn store_replication_progress(dir: &mut dyn KvWrite, progress: &[(u32, u64, u64)]) -> Result<()> {
    let bytes = serde_json::to_vec(progress).map_err(|_| PgError::internal("cannot encode replication progress"))?;
    dir.put(&keys::meta_key(META_REPLICATION_PROGRESS), &bytes)
}

const META_REPLICATION_PROGRESS: &str = "replorigin";

/// `Morigin` decoded, if present.
pub fn origin(dir: &dyn KvRead) -> Result<Option<ExportOrigin>> {
    match dir.get(&keys::meta_key(meta::META_ORIGIN))? {
        Some(value) => ExportOrigin::from_json(&value).map(Some),
        None => Ok(None),
    }
}

/// Write `B`+id → `rec.encode()` (does NOT touch `N`; callers maintain the name index).
pub fn store_record(dir: &mut dyn KvWrite, rec: &BranchRecord) -> Result<()> {
    let bytes = rec.encode()?;
    dir.put(&keys::branch_key(&rec.id), &bytes)
}

/// Write `N`+name → id bytes.
pub fn store_name(dir: &mut dyn KvWrite, name: &str, id: &BranchId) -> Result<()> {
    dir.put(&keys::name_key(name), id.as_bytes())
}

/// Delete `N`+name; returns whether it existed.
pub fn remove_name(dir: &mut dyn KvWrite, name: &str) -> Result<bool> {
    dir.delete(&keys::name_key(name))
}

/// Write `Mformat` = `DIRECTORY_FORMAT_VERSION`.
pub fn store_format(dir: &mut dyn KvWrite) -> Result<()> {
    dir.put(&keys::meta_key(meta::META_FORMAT), &meta::encode_format(DIRECTORY_FORMAT_VERSION))
}

/// Write `Mdefault_branch` (or delete it when `id` is None).
pub fn store_default_branch(dir: &mut dyn KvWrite, id: Option<&BranchId>) -> Result<()> {
    let k = keys::meta_key(meta::META_DEFAULT_BRANCH);
    match id {
        Some(id) => dir.put(&k, &meta::encode_default_branch(id)),
        None => dir.delete(&k).map(|_| ()),
    }
}

/// `Mnext_xid` decoded; `None` in files written before row versions.
pub fn next_xid(dir: &dyn KvRead) -> Result<Option<u64>> {
    dir.get(&keys::meta_key(meta::META_NEXT_XID))?.map(|v| meta::decode_next_xid(&v)).transpose()
}

/// `Moldest_xid` decoded; `None` in files that began at `FirstNormalTransactionId`.
pub fn oldest_xid(dir: &dyn KvRead) -> Result<Option<u64>> {
    dir.get(&keys::meta_key(meta::META_OLDEST_XID))?.map(|v| meta::decode_next_xid(&v)).transpose()
}

/// `Mattribute_version` decoded; `None` in files that never gave one out.
pub fn attribute_version(dir: &dyn KvRead) -> Result<Option<u64>> {
    let value = dir.get(&keys::meta_key(meta::META_ATTRIBUTE_VERSION))?;
    value
        .map(|v| v.try_into().map(u64::from_le_bytes).map_err(|_| crate::error::directory_corrupt("bad attribute version marker")))
        .transpose()
}

/// Raise `Mattribute_version` to `version`, if it is below.
pub fn raise_attribute_version(dir: &mut dyn KvWrite, version: u64) -> Result<()> {
    if attribute_version(dir)?.is_some_and(|stored| stored >= version) {
        return Ok(());
    }
    dir.put(&keys::meta_key(meta::META_ATTRIBUTE_VERSION), &version.to_le_bytes())
}

/// Write `Moldest_xid`.
pub fn store_oldest_xid(dir: &mut dyn KvWrite, oldest: u64) -> Result<()> {
    dir.put(&keys::meta_key(meta::META_OLDEST_XID), &oldest.to_le_bytes())
}

/// Write `Mnext_xid`.
pub fn store_next_xid(dir: &mut dyn KvWrite, next: u64) -> Result<()> {
    dir.put(&keys::meta_key(meta::META_NEXT_XID), &next.to_le_bytes())
}

/// Key prefix of the transactions of two-phase commit that are prepared and not yet resolved. A value
/// starts with a format byte, the branch id and the database of the transaction.
const PREPARED: &str = "prepared:";

/// Every prepared transaction as `(gid, record)`, in gid order.
pub fn prepared_records(dir: &dyn KvRead) -> Result<Vec<(String, Vec<u8>)>> {
    let prefix = keys::meta_key(PREPARED);
    let mut out = Vec::new();
    for entry in dir.scan(std::ops::Bound::Included(&prefix), std::ops::Bound::Unbounded)? {
        let (key, value) = entry?;
        let Some(gid) = key.strip_prefix(prefix.as_slice()) else { break };
        let gid = String::from_utf8(gid.to_vec())
            .map_err(|_| PgError::corruption("invalid identifier of a prepared transaction"))?;
        out.push((gid, value.to_vec()));
    }
    Ok(out)
}

pub fn store_prepared(dir: &mut dyn KvWrite, gid: &str, record: &[u8]) -> Result<()> {
    dir.put(&keys::meta_key(&format!("{PREPARED}{gid}")), record)
}

pub fn remove_prepared(dir: &mut dyn KvWrite, gid: &str) -> Result<()> {
    dir.delete(&keys::meta_key(&format!("{PREPARED}{gid}")))?;
    Ok(())
}

/// Refuse to delete or move a branch that a prepared transaction has still to commit into.
pub fn require_no_prepared(dir: &dyn KvRead, branch: &BranchId, name: &str) -> Result<()> {
    let count = prepared_records(dir)?.iter().filter(|(_, r)| r.get(1..17) == Some(&branch.0[..])).count();
    if count == 0 {
        return Ok(());
    }
    let detail = match count {
        1 => "There is 1 prepared transaction using the branch.".to_string(),
        n => format!("There are {n} prepared transactions using the branch."),
    };
    Err(PgError::new(pgarbor_common::SqlState(*b"55006"), format!("branch \"{name}\" is being used by prepared transactions"))
        .with_detail(detail))
}

/// Write `Morigin`.
pub fn store_origin(dir: &mut dyn KvWrite, origin: &ExportOrigin) -> Result<()> {
    dir.put(&keys::meta_key(meta::META_ORIGIN), &origin.to_json())
}

const META_HISTORY_TRIMMED: &str = "history_trimmed";
const META_FILE_IDENTITY: &str = "file_identity";

/// Store a commit history entry under `H + branch_id + commit_seq(BE)`.
pub fn store_history_entry(dir: &mut dyn KvWrite, entry: &crate::history::HistoryEntry) -> Result<()> {
    dir.put(&entry.key(), &entry.encode_value()?)
}

/// Load a specific commit history entry.
pub fn load_history_entry(
    dir: &dyn KvRead,
    branch: &BranchId,
    commit_seq: pgarbor_common::CommitSeq,
) -> Result<Option<crate::history::HistoryEntry>> {
    let key = crate::history::history_key(branch, commit_seq);
    match dir.get(&key)? {
        Some(value) => crate::history::HistoryEntry::decode_key_value(&key, &value).map(Some),
        None => Ok(None),
    }
}

/// Remove a specific commit history entry; returns whether it existed.
pub fn delete_history_entry(
    dir: &mut dyn KvWrite,
    branch: &BranchId,
    commit_seq: pgarbor_common::CommitSeq,
) -> Result<bool> {
    dir.delete(&crate::history::history_key(branch, commit_seq))
}

/// Remove every canonical `H<branch_id>*` history entry for `branch`; returns the count removed.
pub fn delete_branch_history(dir: &mut dyn KvWrite, branch: &BranchId) -> Result<u64> {
    let prefix = crate::history::history_branch_prefix(branch);
    let mut keys_to_delete = Vec::new();
    for item in dir.scan_prefix(&prefix)? {
        let (key, _) = item?;
        keys_to_delete.push(key);
    }
    let mut removed = 0u64;
    for key in &keys_to_delete {
        if dir.delete(key)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// List all retained history entries for `branch` in ascending `commit_seq` order.
pub fn list_history(dir: &dyn KvRead, branch: &BranchId) -> Result<Vec<crate::history::HistoryEntry>> {
    let prefix = crate::history::history_branch_prefix(branch);
    let mut out = Vec::new();
    for item in dir.scan_prefix(&prefix)? {
        let (key, value) = item?;
        out.push(crate::history::HistoryEntry::decode_key_value(&key, &value)?);
    }
    Ok(out)
}

/// Latest retained history entry for `branch` (O(log N) via reverse scan).
pub fn latest_history_entry(
    dir: &dyn KvRead,
    branch: &BranchId,
) -> Result<Option<crate::history::HistoryEntry>> {
    let mut end_inc = crate::history::history_branch_prefix(branch);
    let mut bumped = false;
    for b in end_inc.iter_mut().rev() {
        if *b < u8::MAX {
            *b += 1;
            bumped = true;
            break;
        }
        *b = 0;
    }
    let upper = if bumped {
        Bound::Excluded(end_inc.as_slice())
    } else {
        Bound::Unbounded
    };
    let lower_prefix = crate::history::history_branch_prefix(branch);
    let mut it = dir.scan_rev(Bound::Included(lower_prefix.as_slice()), upper)?;
    match it.next().transpose()? {
        Some((key, value)) if key.starts_with(&lower_prefix) => {
            crate::history::HistoryEntry::decode_key_value(&key, &value).map(Some)
        }
        _ => Ok(None),
    }
}

/// Find the last retained commit at or before `target_time_us`. Returns an error naming the
/// oldest retained time when `target_time_us` is outside the window (no nearest match).
pub fn lookup_history_at_time(
    dir: &dyn KvRead,
    branch: &BranchId,
    branch_name: &str,
    target_time_us: u64,
) -> Result<crate::history::HistoryEntry> {
    let entries = list_history(dir, branch)?;
    let Some(oldest) = entries.first() else {
        return Err(PgError::new(
            pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("no history is recorded for branch \"{branch_name}\""),
        ));
    };
    if target_time_us < oldest.time_us {
        return Err(PgError::new(
            pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!(
                "requested time {} is outside the retained history window for branch \"{branch_name}\" (oldest retained: {})",
                crate::history::format_unix_us_rfc3339(target_time_us),
                crate::history::format_unix_us_rfc3339(oldest.time_us),
            ),
        ));
    }
    entries
        .into_iter()
        .rev()
        .find(|e| e.time_us <= target_time_us)
        .ok_or_else(|| {
            PgError::new(
                pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("no history entry found for branch \"{branch_name}\""),
            )
        })
}

/// Find the last retained commit at or before `lsn` (`commit_seq * 4096`). Returns an error
/// naming the oldest retained LSN and timestamp when outside the window (no nearest match).
pub fn lookup_history_at_lsn(
    dir: &dyn KvRead,
    branch: &BranchId,
    branch_name: &str,
    lsn: u64,
) -> Result<crate::history::HistoryEntry> {
    let target_seq = crate::history::lsn_to_commit_seq(lsn);
    let entries = list_history(dir, branch)?;
    let Some(oldest) = entries.first() else {
        return Err(PgError::new(
            pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("no history is recorded for branch \"{branch_name}\""),
        ));
    };
    if target_seq < oldest.commit_seq {
        return Err(PgError::new(
            pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!(
                "requested LSN {} is outside the retained history window for branch \"{branch_name}\" (oldest retained: {} at {})",
                crate::history::format_lsn(lsn),
                crate::history::format_lsn(crate::history::commit_seq_to_lsn(oldest.commit_seq)),
                crate::history::format_unix_us_rfc3339(oldest.time_us),
            ),
        ));
    }
    entries
        .into_iter()
        .rev()
        .find(|e| e.commit_seq <= target_seq)
        .ok_or_else(|| {
            PgError::new(
                pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("no history entry found for branch \"{branch_name}\""),
            )
        })
}

/// Read `Mhistory_trimmed` metadata if present.
pub fn history_trim_info(dir: &dyn KvRead) -> Result<Option<crate::history::HistoryTrimInfo>> {
    match dir.get(&keys::meta_key(META_HISTORY_TRIMMED))? {
        Some(value) => serde_json::from_slice(&value)
            .map(Some)
            .map_err(|_| error::directory_corrupt("bad history trim metadata")),
        None => Ok(None),
    }
}

/// Write `Mhistory_trimmed` metadata.
pub fn store_history_trim_info(
    dir: &mut dyn KvWrite,
    info: &crate::history::HistoryTrimInfo,
) -> Result<()> {
    let bytes = serde_json::to_vec(info)
        .map_err(|_| PgError::internal("cannot encode history trim metadata"))?;
    dir.put(&keys::meta_key(META_HISTORY_TRIMMED), &bytes)
}

/// Read `Mfile_identity` metadata (`(dev, ino, page_generation)`) if present.
pub fn file_identity(dir: &dyn KvRead) -> Result<Option<crate::history::FileIdentityRecord>> {
    match dir.get(&keys::meta_key(META_FILE_IDENTITY))? {
        Some(value) => crate::history::FileIdentityRecord::decode(&value).map(Some),
        None => Ok(None),
    }
}

/// Write `Mfile_identity` metadata.
pub fn store_file_identity(
    dir: &mut dyn KvWrite,
    rec: &crate::history::FileIdentityRecord,
) -> Result<()> {
    dir.put(&keys::meta_key(META_FILE_IDENTITY), &rec.encode())
}

/// Classify a key (re-export for doctor tooling).
pub fn classify_key(key: &[u8]) -> DirKey {
    keys::classify(key)
}

/// Helper for error paths: `error::branch_not_found` for names, `branch_id_not_found` for ids.
pub fn not_found(branch: &BranchRef) -> PgError {
    match branch {
        BranchRef::Name(n) => error::branch_not_found(n),
        BranchRef::Id(id) => error::branch_id_not_found(id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::{CommitSeq, DatabaseUuid, MemKv, PageId};

    fn active(id: u8, name: &str) -> BranchRecord {
        BranchRecord::new_active(BranchId([id; 16]), name, None, PageId(0), CommitSeq(1), 1000)
    }

    fn deleted(id: u8, name: &str) -> BranchRecord {
        let mut r = active(id, name);
        r.state = crate::record::BranchState::Deleted;
        r.deleted_at_seq = CommitSeq(2);
        r.deleted_unix_ms = 2000;
        r
    }

    fn err_of<T: std::fmt::Debug>(r: Result<T>) -> PgError {
        match r {
            Ok(v) => panic!("expected an error, got {v:?}"),
            Err(e) => e,
        }
    }

    fn put_record(kv: &mut MemKv, rec: &BranchRecord) {
        store_record(kv, rec).unwrap();
    }

    #[test]
    fn empty_directory_is_empty() {
        let kv = MemKv::default();
        assert_eq!(check_format(&kv).unwrap(), DirectoryStatus::Empty);
    }

    #[test]
    fn format_marker_is_ready() {
        let mut kv = MemKv::default();
        store_format(&mut kv).unwrap();
        assert_eq!(check_format(&kv).unwrap(), DirectoryStatus::Ready);
    }

    #[test]
    fn unsupported_format_version_is_xx001() {
        let mut kv = MemKv::default();
        kv.put(&keys::meta_key(meta::META_FORMAT), &2u32.to_le_bytes()).unwrap();
        let e = err_of(check_format(&kv));
        assert_eq!(e.sqlstate.code(), "XX001");
        assert_eq!(e.message, "unsupported branch directory format version 2");
    }

    #[test]
    fn missing_marker_with_keys_is_xx001() {
        let mut kv = MemKv::default();
        put_record(&mut kv, &active(1, "main"));
        let e = err_of(check_format(&kv));
        assert_eq!(e.sqlstate.code(), "XX001");
        assert_eq!(e.message, "branch directory is corrupt: missing format marker");
    }

    #[test]
    fn list_sorts_by_name_then_id_and_filters_deleted() {
        let mut kv = MemKv::default();
        store_format(&mut kv).unwrap();
        put_record(&mut kv, &active(0x01, "beta"));
        put_record(&mut kv, &active(0x10, "alpha"));
        put_record(&mut kv, &deleted(0x05, "alpha"));

        let all = list(&kv, true).unwrap();
        let ids: Vec<u8> = all.iter().map(|r| r.id.0[0]).collect();
        assert_eq!(ids, vec![0x05, 0x10, 0x01]);

        let live = list(&kv, false).unwrap();
        let ids: Vec<u8> = live.iter().map(|r| r.id.0[0]).collect();
        assert_eq!(ids, vec![0x10, 0x01]);
    }

    #[test]
    fn resolve_by_name_and_id() {
        let mut kv = MemKv::default();
        store_format(&mut kv).unwrap();
        put_record(&mut kv, &active(0x10, "alpha"));
        store_name(&mut kv, "alpha", &BranchId([0x10; 16])).unwrap();

        let by_name = resolve(&kv, &BranchRef::name("alpha")).unwrap();
        assert_eq!(by_name.id, BranchId([0x10; 16]));
        let by_id = resolve(&kv, &BranchRef::Id(BranchId([0x10; 16]))).unwrap();
        assert_eq!(by_id.name, "alpha");

        let e = err_of(resolve(&kv, &BranchRef::name("nope")));
        assert_eq!(e.sqlstate.code(), "42704");
        assert_eq!(e.message, "branch \"nope\" does not exist");
    }

    #[test]
    fn resolve_deleted_id_is_deleted_but_any_state_returns_it() {
        let mut kv = MemKv::default();
        put_record(&mut kv, &deleted(0x05, "alpha"));
        let id = BranchRef::Id(BranchId([0x05; 16]));

        let e = err_of(resolve(&kv, &id));
        assert_eq!(e.sqlstate.code(), "42704");
        assert_eq!(e.message, "branch \"alpha\" has been deleted");
        assert!(e.detail.as_deref().unwrap_or("").starts_with("Branch id: "));

        let rec = resolve_any_state(&kv, &id).unwrap();
        assert_eq!(rec.state, crate::record::BranchState::Deleted);

        // Names never see deleted branches, even through resolve_any_state.
        store_name(&mut kv, "alpha", &BranchId([0x05; 16])).unwrap();
        let e = err_of(resolve_any_state(&kv, &BranchRef::name("alpha")));
        assert_eq!(e.sqlstate.code(), "XX001");
        assert!(e.message.contains("name \"alpha\" points to deleted branch"), "{}", e.message);
    }

    #[test]
    fn dangling_name_entry_is_xx001() {
        let mut kv = MemKv::default();
        store_name(&mut kv, "ghost", &BranchId([0x77; 16])).unwrap();
        let e = err_of(resolve(&kv, &BranchRef::name("ghost")));
        assert_eq!(e.sqlstate.code(), "XX001");
        assert!(e.message.starts_with("branch directory is corrupt: name \"ghost\" points to missing branch "));
    }

    #[test]
    fn name_entry_pointing_at_deleted_record_is_xx001() {
        let mut kv = MemKv::default();
        put_record(&mut kv, &deleted(0x05, "alpha"));
        store_name(&mut kv, "alpha", &BranchId([0x05; 16])).unwrap();
        let e = err_of(resolve(&kv, &BranchRef::name("alpha")));
        assert_eq!(e.sqlstate.code(), "XX001");
        assert!(e.message.contains("points to deleted branch"), "{}", e.message);
    }

    #[test]
    fn name_entry_pointing_at_other_name_is_xx001() {
        let mut kv = MemKv::default();
        put_record(&mut kv, &active(0x10, "alpha"));
        store_name(&mut kv, "beta", &BranchId([0x10; 16])).unwrap();
        let e = err_of(resolve(&kv, &BranchRef::name("beta")));
        assert_eq!(e.sqlstate.code(), "XX001");
        assert!(e.message.ends_with("named \"alpha\""), "{}", e.message);
    }

    #[test]
    fn malformed_name_value_is_xx001() {
        let mut kv = MemKv::default();
        kv.put(&keys::name_key("bad"), b"short").unwrap();
        let e = err_of(lookup_name(&kv, "bad"));
        assert_eq!(e.sqlstate.code(), "XX001");
        assert_eq!(e.message, "branch directory is corrupt: name entry \"bad\" has a malformed id");
    }

    #[test]
    fn record_key_id_mismatch_is_xx001() {
        let mut kv = MemKv::default();
        let rec = active(0x02, "alpha");
        kv.put(&keys::branch_key(&BranchId([0x01; 16])), &rec.encode().unwrap()).unwrap();
        let e = err_of(load_record(&kv, &BranchId([0x01; 16])));
        assert_eq!(e.sqlstate.code(), "XX001");
        assert!(e.message.starts_with("branch directory is corrupt: branch record "), "{}", e.message);
        assert!(e.message.contains(" has id "), "{}", e.message);
    }

    #[test]
    fn default_branch_and_origin_roundtrip() {
        let mut kv = MemKv::default();
        assert_eq!(default_branch(&kv).unwrap(), None);
        assert_eq!(origin(&kv).unwrap(), None);

        let id = BranchId([0x33; 16]);
        store_default_branch(&mut kv, Some(&id)).unwrap();
        assert_eq!(default_branch(&kv).unwrap(), Some(id));
        store_default_branch(&mut kv, None).unwrap();
        assert_eq!(default_branch(&kv).unwrap(), None);

        let o = ExportOrigin {
            source_db_uuid: DatabaseUuid([1; 16]).to_hyphenated(),
            source_branch_id: BranchId([2; 16]).to_hyphenated(),
            source_branch_name: "feature".into(),
            source_commit_seq: 9,
            exported_unix_ms: 5,
            strategy: "copy".into(),
        };
        store_origin(&mut kv, &o).unwrap();
        assert_eq!(origin(&kv).unwrap(), Some(o));
    }

    #[test]
    fn remove_name_reports_presence() {
        let mut kv = MemKv::default();
        store_name(&mut kv, "x", &BranchId([9; 16])).unwrap();
        assert!(remove_name(&mut kv, "x").unwrap());
        assert!(!remove_name(&mut kv, "x").unwrap());
    }
}
