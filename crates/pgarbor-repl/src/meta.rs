//! Replication identity and lineage metadata stored in the container directory tree under
//! forward-compatible `M*` keys, with commit history stored in the canonical `H` namespace so
//! `BranchRootResolver` traces and remaps roots across `compact()` and `reclaim_punch()`.
use std::time::{SystemTime, UNIX_EPOCH};

use pgarbor::Database;
use pgarbor_branches::history::{HistoryEntry as BranchHistoryEntry, HISTORY_PREFIX};
use pgarbor_branches::record::DatabaseRoot;
use pgarbor_branches::{directory, BranchRecord};
use pgarbor_common::{BranchId, CommitSeq, KvRead, KvWrite, PageId, PgError, Result, SqlState};
use pgarbor_storage::format::consts::FEATURE_HISTORY_RECLAIM;

use crate::protocol::{read_arr, read_i64_be, read_u32_le, read_u64_le, read_u8, HelloMsg};
use crate::{
    hex16, HistoryEntry, ReplicationIdentity, WriterHistoryEntry, MAX_WRITER_HISTORY,
    META_PAGE_GENERATION, META_STANDBY_MODE, META_WRITER_EPOCH, META_WRITER_HISTORY,
    META_WRITER_ID, REPL_PROTOCOL_VERSION,
};

pub(crate) fn diverged_err(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, msg)
}

pub(crate) fn now_unix_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub(crate) fn random_id16() -> [u8; 16] {
    let mut id = [0u8; 16];
    loop {
        rand::fill(&mut id);
        if id != [0u8; 16] {
            return id;
        }
    }
}

pub(crate) fn encode_writer_history(entries: &[WriterHistoryEntry]) -> Vec<u8> {
    let slice = if entries.len() > MAX_WRITER_HISTORY {
        &entries[entries.len() - MAX_WRITER_HISTORY..]
    } else {
        entries
    };
    let mut out = Vec::with_capacity(4 + slice.len() * 24);
    out.extend_from_slice(&(slice.len() as u32).to_le_bytes());
    for e in slice {
        out.extend_from_slice(&e.writer_id);
        out.extend_from_slice(&e.max_commit_seq.to_le_bytes());
    }
    out
}

pub(crate) fn decode_writer_history(bytes: &[u8]) -> Result<Vec<WriterHistoryEntry>> {
    let mut pos = 0;
    let count = read_u32_le(bytes, &mut pos)? as usize;
    if count > MAX_WRITER_HISTORY * 4 {
        return Err(PgError::corruption("writer history exceeds limit"));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let writer_id = read_arr::<16>(bytes, &mut pos)?;
        let max_commit_seq = read_u64_le(bytes, &mut pos)?;
        out.push(WriterHistoryEntry { writer_id, max_commit_seq });
    }
    if pos != bytes.len() {
        return Err(PgError::corruption("trailing bytes in writer history"));
    }
    Ok(out)
}

pub(crate) fn encode_history_entry(e: &HistoryEntry) -> Result<Vec<u8>> {
    let extra_len = u32::try_from(e.extra_databases.len()).map_err(|_| {
        PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "replication history entry extra_databases count exceeds u32::MAX",
        )
    })?;
    let mut out = Vec::with_capacity(1 + 16 + 8 + 8 + 8 + 8 + 4 + e.extra_databases.len() * 12);
    out.push(1);
    out.extend_from_slice(&e.branch_id);
    out.extend_from_slice(&e.commit_seq.to_le_bytes());
    out.extend_from_slice(&e.unix_us.to_be_bytes());
    out.extend_from_slice(&e.data_root.to_le_bytes());
    out.extend_from_slice(&e.directory_root.to_le_bytes());
    out.extend_from_slice(&extra_len.to_le_bytes());
    for &(oid, root) in &e.extra_databases {
        out.extend_from_slice(&oid.to_le_bytes());
        out.extend_from_slice(&root.to_le_bytes());
    }
    Ok(out)
}

pub(crate) fn decode_history_entry(bytes: &[u8]) -> Result<HistoryEntry> {
    let mut pos = 0;
    let ver = read_u8(bytes, &mut pos)?;
    if ver != 1 {
        return Err(PgError::corruption(format!("unsupported replication history entry version {ver}")));
    }
    let branch_id = read_arr::<16>(bytes, &mut pos)?;
    let commit_seq = read_u64_le(bytes, &mut pos)?;
    let unix_us = read_i64_be(bytes, &mut pos)?;
    let data_root = read_u64_le(bytes, &mut pos)?;
    let directory_root = read_u64_le(bytes, &mut pos)?;
    let extra_len = read_u32_le(bytes, &mut pos)? as usize;
    if extra_len > 65_536 {
        return Err(PgError::corruption("too many extra databases in history entry"));
    }
    let mut extra_databases = Vec::with_capacity(extra_len);
    for _ in 0..extra_len {
        let oid = read_u32_le(bytes, &mut pos)?;
        let root = read_u64_le(bytes, &mut pos)?;
        extra_databases.push((oid, root));
    }
    if pos != bytes.len() {
        return Err(PgError::corruption("trailing bytes in history entry"));
    }
    Ok(HistoryEntry { branch_id, commit_seq, unix_us, data_root, directory_root, extra_databases })
}

pub(crate) fn to_canonical_history(e: &HistoryEntry) -> Result<BranchHistoryEntry> {
    let mut extra_databases: Vec<DatabaseRoot> = e
        .extra_databases
        .iter()
        .map(|&(db_oid, root)| DatabaseRoot { db_oid, root: PageId(root) })
        .collect();
    extra_databases.sort_by_key(|d| d.db_oid);
    let canonical = BranchHistoryEntry {
        branch: BranchId(e.branch_id),
        commit_seq: CommitSeq(e.commit_seq),
        time_us: u64::try_from(e.unix_us).unwrap_or(0),
        data_root: PageId(e.data_root),
        extra_databases,
    };
    if let Err(msg) = canonical.validate() {
        return Err(PgError::corruption(format!("invalid replication history entry: {msg}")));
    }
    Ok(canonical)
}

pub(crate) fn from_canonical_history(e: &BranchHistoryEntry) -> HistoryEntry {
    HistoryEntry {
        branch_id: e.branch.0,
        commit_seq: e.commit_seq.0,
        unix_us: i64::try_from(e.time_us).unwrap_or(i64::MAX),
        data_root: e.data_root.0,
        // Canonical `H` entries live inside the directory tree and intentionally do not pin
        // `directory_root` (avoids self-referential GC cycles).
        directory_root: 0,
        extra_databases: e.extra_databases.iter().map(|d| (d.db_oid, d.root.0)).collect(),
    }
}

/// Import missing replication history entries into the canonical `H` namespace.
pub(crate) fn import_canonical_history(dir: &mut dyn KvWrite, entries: &[HistoryEntry]) -> Result<usize> {
    let mut imported = 0usize;
    for h in entries {
        let branch_id = BranchId(h.branch_id);
        let commit_seq = CommitSeq(h.commit_seq);
        if directory::load_history_entry(&*dir, &branch_id, commit_seq)?.is_none() {
            let canonical = to_canonical_history(h)?;
            directory::store_history_entry(dir, &canonical)?;
            imported += 1;
        }
    }
    Ok(imported)
}

pub(crate) fn read_identity_from_kv(
    dir: &dyn KvRead,
    db_uuid: [u8; 16],
    commit_seq: u64,
    page_count: u64,
) -> Result<ReplicationIdentity> {
    let writer_id = match dir.get(META_WRITER_ID)? {
        Some(v) => <[u8; 16]>::try_from(v.as_slice())
            .map_err(|_| PgError::corruption("malformed Mwriter_id"))?,
        None => [0u8; 16],
    };
    let writer_epoch = match dir.get(META_WRITER_EPOCH)? {
        Some(v) => u64::from_le_bytes(
            <[u8; 8]>::try_from(v.as_slice())
                .map_err(|_| PgError::corruption("malformed Mwriter_epoch"))?,
        ),
        None => 0,
    };
    let page_generation = match dir.get(META_PAGE_GENERATION)? {
        Some(v) => u64::from_le_bytes(
            <[u8; 8]>::try_from(v.as_slice())
                .map_err(|_| PgError::corruption("malformed Mpage_generation"))?,
        ),
        None => 0,
    };
    let standby_mode = match dir.get(META_STANDBY_MODE)? {
        Some(v) => v.first().copied().unwrap_or(0) != 0,
        None => false,
    };
    let writer_history = match dir.get(META_WRITER_HISTORY)? {
        Some(v) => decode_writer_history(&v)?,
        None => Vec::new(),
    };
    Ok(ReplicationIdentity {
        db_uuid,
        writer_id,
        writer_epoch,
        page_generation,
        commit_seq,
        page_count,
        standby_mode,
        writer_history,
    })
}

/// Read the current replication identity from an open database.
pub fn read_identity(db: &Database) -> Result<ReplicationIdentity> {
    let snap = db.engine().container().snapshot();
    let sb = snap.superblock();
    read_identity_from_kv(&snap.directory(), sb.db_uuid.0, sb.commit_seq.0, sb.page_count)
}

/// Record a fresh random `writer_id` on a writable primary open while preserving prior
/// lineage inside `Mwriter_history` so cleanly disconnected standbys can resume incrementally.
/// Refuses read-only databases (`25006`) and databases still in standby mode (`55000`).
pub fn init_primary_identity(db: &Database) -> Result<ReplicationIdentity> {
    let container = db.engine().container();
    if container.is_read_only() {
        return Err(PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "cannot initialize replication identity on a read-only database",
        ));
    }
    let mut w = container.begin_write()?;
    let base_sb = *w.base_superblock();
    let dir_root = w.directory_root();
    let next_seq = w.commit_seq().0;
    let mut t = w.tree(dir_root);
    let current = read_identity_from_kv(&t, base_sb.db_uuid.0, base_sb.commit_seq.0, base_sb.page_count)?;
    if current.standby_mode {
        return Err(diverged_err(
            "database is in standby mode; run `pgarbor promote` before starting a primary replication stream",
        ));
    }
    let mut new_writer_id = random_id16();
    while new_writer_id == current.writer_id {
        new_writer_id = random_id16();
    }
    let mut history = current.writer_history;
    if current.writer_id != [0u8; 16] {
        if let Some(entry) = history.iter_mut().find(|e| e.writer_id == current.writer_id) {
            entry.max_commit_seq = entry.max_commit_seq.max(base_sb.commit_seq.0);
        } else {
            history.push(WriterHistoryEntry {
                writer_id: current.writer_id,
                max_commit_seq: base_sb.commit_seq.0,
            });
        }
    }
    history.push(WriterHistoryEntry { writer_id: new_writer_id, max_commit_seq: next_seq });
    if history.len() > MAX_WRITER_HISTORY {
        let drop_n = history.len() - MAX_WRITER_HISTORY;
        history.drain(0..drop_n);
    }
    t.put(META_WRITER_ID, &new_writer_id)?;
    t.put(META_WRITER_EPOCH, &current.writer_epoch.to_le_bytes())?;
    t.put(META_PAGE_GENERATION, &current.page_generation.to_le_bytes())?;
    t.put(META_WRITER_HISTORY, &encode_writer_history(&history))?;
    t.put(META_STANDBY_MODE, &[0])?;
    let new_dir = t.root();
    w.set_directory_root(new_dir);
    let committed_seq = w.commit()?;
    let after_sb = container.superblock();
    Ok(ReplicationIdentity {
        db_uuid: after_sb.db_uuid.0,
        writer_id: new_writer_id,
        writer_epoch: current.writer_epoch,
        page_generation: current.page_generation,
        commit_seq: committed_seq.0,
        page_count: after_sb.page_count,
        standby_mode: false,
        writer_history: history,
    })
}

/// Bump `Mpage_generation` (call after `compact()` renumbers page IDs).
pub fn bump_page_generation(db: &Database) -> Result<u64> {
    let container = db.engine().container();
    if container.is_read_only() {
        return Err(PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "cannot bump page generation on a read-only database",
        ));
    }
    let mut w = container.begin_write()?;
    let dir_root = w.directory_root();
    let mut t = w.tree(dir_root);
    let max_gen = pgarbor_storage::wal::read_page_generation_kv(&t)?;
    let next = max_gen
        .checked_add(1)
        .ok_or_else(|| PgError::internal("page generation counter overflow"))?;
    t.put(META_PAGE_GENERATION, &next.to_le_bytes())?;
    let new_dir = t.root();
    w.set_directory_root(new_dir);
    w.set_wal_page_generation(next);
    w.commit()?;
    Ok(next)
}

/// Record a commit-level history entry in the canonical `H<branch_id><commit_seq BE>` index so
/// `BranchRootResolver` traces and remaps its roots across `compact()` and `reclaim_punch()`.
pub fn record_history_entry(db: &Database, entry: &HistoryEntry) -> Result<()> {
    let container = db.engine().container();
    if container.is_read_only() {
        return Err(PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "cannot record replication history on a read-only database",
        ));
    }
    let canonical = to_canonical_history(entry)?;
    let mut w = container.begin_write()?;
    w.require_feature(FEATURE_HISTORY_RECLAIM);
    let dir_root = w.directory_root();
    let mut t = w.tree(dir_root);
    directory::store_history_entry(&mut t, &canonical)?;
    let new_dir = t.root();
    w.set_directory_root(new_dir);
    w.commit()?;
    Ok(())
}

pub(crate) fn read_history_entries_after(dir: &dyn KvRead, after_seq: u64, up_to_seq: u64) -> Result<Vec<HistoryEntry>> {
    let mut out = Vec::new();
    for item in dir.scan_prefix(&[HISTORY_PREFIX])? {
        let (key, val) = item?;
        let entry = BranchHistoryEntry::decode_key_value(&key, &val)?;
        if entry.commit_seq.0 > after_seq && entry.commit_seq.0 <= up_to_seq {
            out.push(from_canonical_history(&entry));
        }
    }
    out.sort_unstable_by_key(|e| (e.commit_seq, e.branch_id));
    Ok(out)
}

pub(crate) fn synthesize_history_entry(dir: &dyn KvRead, commit_seq: u64, directory_root: u64) -> HistoryEntry {
    let default_id = dir
        .get(b"Mdefault_branch")
        .ok()
        .flatten()
        .and_then(|v| <[u8; 16]>::try_from(v.as_slice()).ok())
        .unwrap_or([0u8; 16]);
    let mut data_root = 0u64;
    if default_id != [0u8; 16] {
        let mut bkey = Vec::with_capacity(17);
        bkey.push(b'B');
        bkey.extend_from_slice(&default_id);
        if let Ok(Some(rec)) = dir.get(&bkey)
            && let Ok(decoded) = BranchRecord::decode(&rec)
        {
            data_root = decoded.data_root.0;
        }
    }
    HistoryEntry {
        branch_id: default_id,
        commit_seq,
        unix_us: now_unix_us(),
        data_root,
        directory_root,
        extra_databases: Vec::new(),
    }
}

/// Validate that a follower's reported state is a strict ancestor of `primary`.
/// Fails loudly (`55000`) on any divergence: UUID mismatch, page generation mismatch,
/// writer epoch mismatch, unknown writer ID, or commit/page regression.
pub fn validate_follower_lineage(primary: &ReplicationIdentity, follower: &HelloMsg) -> Result<()> {
    if follower.db_uuid != primary.db_uuid {
        return Err(diverged_err(format!(
            "replication source diverged: database UUID mismatch (primary {}, follower {})",
            hex16(&primary.db_uuid),
            hex16(&follower.db_uuid)
        )));
    }
    if follower.page_generation != primary.page_generation {
        return Err(diverged_err(format!(
            "replication source diverged: page generation mismatch (primary {}, follower {})",
            primary.page_generation, follower.page_generation
        )));
    }
    if follower.writer_epoch != primary.writer_epoch {
        return Err(diverged_err(format!(
            "replication source diverged: writer epoch mismatch (primary {}, follower {}); stale primary cannot silently rejoin",
            primary.writer_epoch, follower.writer_epoch
        )));
    }
    if follower.commit_seq > primary.commit_seq {
        return Err(diverged_err(format!(
            "replication source diverged: follower commit {} is ahead of primary commit {}",
            follower.commit_seq, primary.commit_seq
        )));
    }
    if follower.page_count > primary.page_count {
        return Err(diverged_err(format!(
            "replication source diverged: follower page_count {} exceeds primary page_count {}",
            follower.page_count, primary.page_count
        )));
    }
    if follower.writer_id == [0u8; 16] {
        return Err(diverged_err("replication source diverged: follower reported empty writer_id"));
    }
    if follower.writer_id == primary.writer_id {
        return Ok(());
    }
    match primary.writer_history.iter().find(|e| e.writer_id == follower.writer_id) {
        Some(entry) if follower.commit_seq <= entry.max_commit_seq => Ok(()),
        Some(entry) => Err(diverged_err(format!(
            "replication source diverged: follower writer {} reached commit {}, above lineage cap {}",
            hex16(&follower.writer_id),
            follower.commit_seq,
            entry.max_commit_seq
        ))),
        None => Err(diverged_err(format!(
            "replication source diverged: writer id {} is not in primary lineage",
            hex16(&follower.writer_id)
        ))),
    }
}

/// Verify whether a stale primary identity would be rejected by a promoted primary.
pub fn validate_stale_primary_rejoin(promoted: &ReplicationIdentity, stale: &ReplicationIdentity) -> Result<()> {
    validate_follower_lineage(
        promoted,
        &HelloMsg {
            protocol_version: REPL_PROTOCOL_VERSION,
            standby_id: stale.writer_id,
            has_state: true,
            db_uuid: stale.db_uuid,
            writer_id: stale.writer_id,
            writer_epoch: stale.writer_epoch,
            page_generation: stale.page_generation,
            commit_seq: stale.commit_seq,
            page_count: stale.page_count,
            allow_full_copy: false,
        },
    )
}
