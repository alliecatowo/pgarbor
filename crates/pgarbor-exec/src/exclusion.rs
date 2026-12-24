//! Exclusion constraint enforcement (PG `check_exclusion_or_unique_constraint`): no two rows may make
//! every `existing[i] OP new[i]` true. A NULL value (unless the key is `NULLS NOT DISTINCT`) or a partial-index predicate that is not true takes
//! a row out of the constraint.
//!
//! A check looks at the latest committed rows, not the statement snapshot's, and at the rows other
//! transactions have written but not committed, which each announces once its check has passed,
//! together with a lock that lasts as long as the announcing subtransaction ([`publisher_key`]).
//! Checks of one constraint are serialized by a key lock on the index prefix. A writer marks the row
//! it updates or deletes ([`mark_writer`]), and a conflict with a marked row waits for the writer to
//! finish before it is judged again. An ON CONFLICT probe that finds nothing keeps the locks of the
//! table's constraints until the insert has been checked. Nobody waits for another transaction's row
//! or key while holding such a lock: all of the table's are given up first ([`release_all`]), and the
//! check or probe starts over. A probe takes them in index order, so probes cannot deadlock on them.
//! The search is a scan of the heap, not of the index.
use std::ops::Bound;

use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::{IsolationLevel, WaitPolicy};
use pgarbor_types::{Datum, TypeId};

use crate::eval_call::call_operator;
use crate::index_key;
use crate::rowstore::{self, SCAN_BATCH};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};

/// The values of `row` that take part in the constraint, `None` when the row cannot conflict.
fn values_of(ex: &mut Executor, idx: &IndexDesc, row: &[Datum]) -> Result<Option<Vec<Datum>>> {
    if !index_key::row_in_index(ex, idx, row)? {
        return Ok(None);
    }
    let values = index_key::index_values(ex, idx, row)?;
    Ok((idx.nulls_not_distinct || !values.iter().any(Datum::is_null)).then_some(values))
}

/// An empty range overlaps nothing, so a `WITHOUT OVERLAPS` column must not have one (PG
/// `ExecWithoutOverlapsNotEmpty`). A NULL in another column does not excuse it.
pub(crate) fn reject_empty(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, row: &[Datum]) -> Result<()> {
    if !idx.without_overlaps {
        return Ok(());
    }
    let empty = match index_key::index_values(ex, idx, row)?.last() {
        Some(Datum::Range(r)) => r.is_empty(),
        Some(Datum::Multirange(m)) => m.ranges.is_empty(),
        _ => false,
    };
    if empty {
        let column = idx.keys.last().and_then(|k| k.column).and_then(|attnum| td.cols.iter().find(|c| c.attnum == attnum));
        return Err(PgError::new(
            SqlState::CHECK_VIOLATION,
            format!(
                "empty WITHOUT OVERLAPS value found in column \"{}\" in relation \"{}\"",
                column.map_or("", |c| c.name.as_str()),
                td.name
            ),
        ));
    }
    Ok(())
}

fn conflicts(ex: &mut Executor, idx: &IndexDesc, existing: &[Datum], new: &[Datum]) -> Result<bool> {
    for (i, op) in idx.exclusion.iter().enumerate() {
        let (Some(a), Some(b), Some(key)) = (existing.get(i), new.get(i), idx.keys.get(i)) else {
            return Err(PgError::internal(format!("index \"{}\" has no key for operator {i}", idx.name)));
        };
        // Only `NULLS NOT DISTINCT` gets here with a NULL, which matches another one.
        match (a.is_null(), b.is_null()) {
            (true, true) => continue,
            (false, false) => {}
            _ => return Ok(false),
        }
        let (a, b, ty) = (a.clone(), b.clone(), key.ty);
        if call_operator(ex, op, &[a, b], &[ty, ty], TypeId::BOOL)? != Datum::Bool(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A row that conflicts with the proposed `row`.
pub(crate) struct Conflict {
    pub rowid: u64,
    pub row: Vec<Datum>,
    values: Vec<Datum>,
    new_values: Vec<Datum>,
    /// The stored bytes of the version that conflicts.
    image: Vec<u8>,
}

/// Held by a transaction that writes row `rowid`, until it ends.
fn writer_key(index: Oid, rowid: u64) -> Vec<u8> {
    let mut key = index_key::index_prefix(index).to_vec();
    key.push(0xff);
    key.extend_from_slice(&rowid.to_be_bytes());
    key
}

/// Held by the subtransaction that announces a row, until it is rolled back or the transaction ends.
fn publisher_key(index: Oid, txn: u64, subxact: u32) -> Vec<u8> {
    let mut key = index_key::index_prefix(index).to_vec();
    key.push(0xfe);
    key.extend_from_slice(&txn.to_be_bytes());
    key.extend_from_slice(&subxact.to_be_bytes());
    key
}

/// Called before row `rowid` is deleted from, or updated in, the exclusion constraint of `idx`.
pub(crate) fn mark_writer(ex: &mut Executor, idx: &IndexDesc, rowid: u64) -> Result<()> {
    ex.txn().lock_and_read_latest(&writer_key(idx.oid, rowid), LockMode::ForUpdate, WaitPolicy::Block)?;
    Ok(())
}

/// What one look at a constraint found.
pub(crate) enum Look {
    Clear,
    Conflict(Conflict),
    /// An unfinished writer decides: wait for this key, holding no constraint lock, and look again.
    Wait(Vec<u8>),
}

/// Lock the constraint and look for a row other than `own` that conflicts with `row`. The lock is
/// still held on return when the result is [`Look::Wait`], or [`Look::Clear`] with no `own` row (a
/// probe before an insert).
pub(crate) fn look(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    own: Option<u64>,
    row: &[Datum],
    announce: bool,
) -> Result<Look> {
    reject_empty(ex, td, idx, row)?;
    let Some(new_values) = values_of(ex, idx, row)? else {
        // A stored row outside the constraint: nothing is left to protect with a probe's lock.
        if own.is_some() {
            release(ex, idx)?;
        }
        return Ok(Look::Clear);
    };
    let constraint_key = index_key::index_prefix(idx.oid);
    let mut ticks = 0u32;
    loop {
        ex.tick(&mut ticks)?;
        ex.txn().lock_and_read_latest(&constraint_key, LockMode::ForUpdate, WaitPolicy::Block)?;
        // The pending rows first: one committed in between is then found by the search.
        if let Some(writer) = pending_writer(ex, td, idx, &new_values)? {
            return Ok(Look::Wait(writer));
        }
        let Some(conflict) = search(ex, td, idx, own, &new_values)? else {
            if let Some(rowid) = own {
                if announce {
                    publish(ex, td, idx, rowid)?;
                }
                release(ex, idx)?;
            }
            return Ok(Look::Clear);
        };
        let writer = writer_key(idx.oid, conflict.rowid);
        if !ex.txn().wait_for_key(&writer, WaitPolicy::NoWait)? {
            return Ok(Look::Wait(writer));
        }
        // The writer may have committed between the search and the check.
        if latest_image(ex, td, conflict.rowid)?.is_some_and(|now| now == conflict.image) {
            release(ex, idx)?;
            return Ok(Look::Conflict(conflict));
        }
    }
}

/// [`look`] until no unfinished writer is in the way.
fn find(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    own: u64,
    row: &[Datum],
    announce: bool,
) -> Result<Option<Conflict>> {
    loop {
        match look(ex, td, idx, Some(own), row, announce)? {
            Look::Clear => return Ok(None),
            Look::Conflict(c) => return Ok(Some(c)),
            Look::Wait(writer) => {
                // The writer may need any of the constraint locks before it can finish.
                release_all(ex, td)?;
                ex.txn().wait_for_key(&writer, WaitPolicy::Block)?;
            }
        }
    }
}

/// Lock every constraint of `td` that is checked at once, in index order. No row is evaluated here:
/// an ON CONFLICT insert that an earlier arbiter skips must not run the other constraints'
/// expressions or predicates.
pub(crate) fn lock_all(ex: &mut Executor, td: &TableDesc) -> Result<()> {
    for idx in td.indexes.iter().filter(|i| !i.exclusion.is_empty() && !i.deferrable) {
        let key = index_key::index_prefix(idx.oid);
        ex.txn().lock_and_read_latest(&key, LockMode::ForUpdate, WaitPolicy::Block)?;
    }
    Ok(())
}

/// Give up every constraint lock of `td`.
pub(crate) fn release_all(ex: &mut Executor, td: &TableDesc) -> Result<()> {
    for idx in td.indexes.iter().filter(|i| !i.exclusion.is_empty()) {
        release(ex, idx)?;
    }
    Ok(())
}

/// Give up the lock on the constraint of `idx`.
fn release(ex: &mut Executor, idx: &IndexDesc) -> Result<()> {
    ex.txn().release_key(&index_key::index_prefix(idx.oid))
}

pub(crate) fn latest_image(ex: &mut Executor, td: &TableDesc, rowid: u64) -> Result<Option<Vec<u8>>> {
    let key = rowstore::row_key(td.oid, rowid);
    let range = (Bound::Included(key.as_slice()), Bound::Included(key.as_slice()));
    Ok(ex.txn().latest_scan_vec(range.0, range.1, 1)?.pop().map(|(_, image)| image))
}

/// 40001 if a transaction snapshot cannot see the conflicting row version (PG
/// `ExecCheckTIDVisible`): a later delete or update of the row does not matter. The
/// row is not locked: a conflict with a row someone else has only locked is skipped at once.
pub(crate) fn check_visible(ex: &mut Executor, td: &TableDesc, c: &Conflict) -> Result<()> {
    check_image_visible(ex, td, c.rowid, Some(&c.image))
}

/// [`check_visible`] for the newest version of row `rowid`.
pub(crate) fn check_newest_visible(ex: &mut Executor, td: &TableDesc, rowid: u64) -> Result<()> {
    if ex.txn().isolation().uses_statement_snapshot() {
        return Ok(());
    }
    let image = latest_image(ex, td, rowid)?;
    check_image_visible(ex, td, rowid, image.as_ref())
}

fn check_image_visible(ex: &mut Executor, td: &TableDesc, rowid: u64, image: Option<&Vec<u8>>) -> Result<()> {
    // A row that is found in neither view was never seen.
    if !ex.txn().isolation().uses_statement_snapshot()
        && (image.is_none() || ex.txn().get(&rowstore::row_key(td.oid, rowid))?.as_ref() != image)
    {
        return Err(pgarbor_core::error::serialization_concurrent_update());
    }
    Ok(())
}

/// Let other transactions' checks of `index` see `payload`, what stands for row `rowid` there, until
/// this subtransaction is rolled back or the transaction ends.
pub(crate) fn announce_row(ex: &mut Executor, index: Oid, rowid: u64, payload: &[u8]) -> Result<()> {
    let (txn, subxact) = ex.txn().writer_id();
    // The announced value is the lock to wait on, followed by the payload.
    let mut value = publisher_key(index, txn, subxact);
    ex.txn().lock_and_read_latest(&value, LockMode::ForUpdate, WaitPolicy::Block)?;
    value.extend_from_slice(payload);
    ex.txn().announce(&index_key::index_prefix(index), rowid, value);
    Ok(())
}

/// The lock of an unfinished subtransaction that announced a row of `idx` whose payload `conflicts`.
pub(crate) fn announcer(
    ex: &mut Executor,
    idx: &IndexDesc,
    mut conflicts: impl FnMut(&mut Executor, &[u8]) -> Result<bool>,
) -> Result<Option<Vec<u8>>> {
    let mut ticks = 0u32;
    let key_len = publisher_key(idx.oid, 0, 0).len();
    for (_, value) in ex.txn().announced_by_others(&index_key::index_prefix(idx.oid)) {
        ex.tick(&mut ticks)?;
        let Some((writer, payload)) = value.split_at_checked(key_len) else {
            return Err(PgError::internal(format!("short announcement for index \"{}\"", idx.name)));
        };
        // A free lock means the write was rolled back to a savepoint.
        if conflicts(ex, payload)? && !ex.txn().wait_for_key(writer, WaitPolicy::NoWait)? {
            return Ok(Some(writer.to_vec()));
        }
    }
    Ok(None)
}

/// Let other transactions' checks see row `rowid`, which has just passed this one's.
fn publish(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64) -> Result<()> {
    let Some(image) = latest_image(ex, td, rowid)? else { return Ok(()) };
    announce_row(ex, idx.oid, rowid, &image)
}

/// The lock of an unfinished subtransaction whose uncommitted row conflicts with `new_values`.
fn pending_writer(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, new_values: &[Datum]) -> Result<Option<Vec<u8>>> {
    announcer(ex, idx, |ex, image| {
        let other = rowstore::decode_row(td, image, None)?;
        match values_of(ex, idx, &other)? {
            Some(values) => conflicts(ex, idx, &values, new_values),
            None => Ok(false),
        }
    })
}

/// The first latest-committed row other than `own` that conflicts.
fn search(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    own: Option<u64>,
    new_values: &[Datum],
) -> Result<Option<Conflict>> {
    let prefix = rowstore::row_key(td.oid, 0)[..4].to_vec();
    let upper = prefix_upper_bound(&prefix);
    let mut last: Option<Vec<u8>> = None;
    let mut ticks = 0u32;
    loop {
        let batch = ex.txn().latest_scan_vec(
            last.as_deref().map_or(Bound::Included(prefix.as_slice()), Bound::Excluded),
            upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
            SCAN_BATCH,
        )?;
        for (key, value) in &batch {
            ex.tick(&mut ticks)?;
            let rowid = rowstore::rowid_of_key(key)?;
            if Some(rowid) == own {
                continue;
            }
            let other = rowstore::decode_row(td, value, None)?;
            let Some(values) = values_of(ex, idx, &other)? else { continue };
            if conflicts(ex, idx, &values, new_values)? {
                let (new_values, image) = (new_values.to_vec(), value.clone());
                return Ok(Some(Conflict { rowid, row: other, values, new_values, image }));
            }
        }
        if batch.len() < SCAN_BATCH {
            return Ok(None);
        }
        last = batch.into_iter().last().map(|(k, _)| k);
    }
}

pub(crate) fn violation(ex: &Executor, td: &TableDesc, idx: &IndexDesc, c: &Conflict, building: bool) -> Result<PgError> {
    let name = idx.violation_name();
    let message = match building {
        true => format!("could not create exclusion constraint \"{name}\""),
        false => format!("conflicting key value violates exclusion constraint \"{name}\""),
    };
    let detail = if crate::visible::key(ex, td.oid, idx.keys.iter().map(|k| k.column))? {
        let new = crate::index_maint::key_desc(ex, idx, &c.new_values)?;
        // `Key (a)=(1)` reads `key (a)=(1)` in the middle of the sentence.
        let old = crate::index_maint::key_desc(ex, idx, &c.values)?.replacen("Key", "key", 1);
        format!("{new} conflicts with {}{old}.", if building { "" } else { "existing " })
    } else {
        String::from(if building { "Key conflicts exist." } else { "Key conflicts with existing key." })
    };
    let mut e = PgError::new(SqlState::EXCLUSION_VIOLATION, message).with_detail(detail);
    e = e.with_table(&td.schema, &td.name).with_constraint(name);
    Ok(e)
}

/// 23P01 if the stored row `rowid` conflicts with another row.
pub(crate) fn check(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    match find(ex, td, idx, rowid, row, true)? {
        Some(c) => Err(violation(ex, td, idx, &c, false)?),
        None => Ok(()),
    }
}

/// Verify the rows of a table whose exclusion index was just built.
pub(crate) fn check_all(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<()> {
    let mut cursor = rowstore::HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        // The table is locked against writers: there is nobody to announce the rows to.
        if let Some(c) = find(ex, td, idx, rowid, &row, false)? {
            return Err(violation(ex, td, idx, &c, true)?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::runtime::Runtime;
    use pgarbor_core::{Engine, EngineOptions, SessionRequest, TxnKind, TxnOptions};
    use pgarbor_types::IoConfig;
    use pgarbor_catalog::model::RelKind;
    use pgarbor_common::kv::{KvRead, KvWrite};
    use std::cell::Cell;

    #[test]
    fn visibility_is_judged_on_the_version_that_conflicted() {
        let path = std::env::temp_dir().join(format!("pgarbor-exclusion-visible-{}.pga", std::process::id()));
        let engine = Engine::create(&path, &EngineOptions::default()).unwrap();
        let session = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let other = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let (guc, services, cell) = (NoGuc, NoServices, Cell::new(1));
        let td = TableDesc {
            oid: 16400,
            schema: "public".to_string(),
            name: "t".to_string(),
            kind: RelKind::Table,
            cols: Vec::new(),
            indexes: Vec::new(),
            unfinished: Vec::new(),
            checks: Vec::new(),
            virtual_not_null: Vec::new(),
            stored_generated: Vec::new(),
            renamed_labels: None,
            toast_target: None,
            fill_reserve: 0,
            fks_out: Vec::new(),
            fks_in: Vec::new(),
        };
        let key = rowstore::row_key(td.oid, 1);
        // Another session writes the row, or deletes it, and commits.
        let write = |value: Option<&[u8]>| {
            let mut txn = engine.begin(&other, &TxnOptions::default()).unwrap();
            txn.begin_statement().unwrap();
            let mut kv = txn.kv("UPDATE");
            match value {
                Some(value) => kv.put(&key, value).unwrap(),
                None => drop(kv.delete(&key).unwrap()),
            }
            txn.commit().unwrap();
        };
        write(Some(b"old"));

        let options = TxnOptions {
            kind: TxnKind::Explicit,
            isolation: IsolationLevel::RepeatableRead,
            ..TxnOptions::default()
        };
        let mut txn = engine.begin(&session, &options).unwrap();
        txn.begin_statement().unwrap();
        let mut kv = txn.kv("INSERT");
        assert_eq!(kv.get(&key).unwrap().as_deref(), Some(&b"old"[..]));
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut kv, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        let conflict = |image: &[u8]| Conflict {
            rowid: 1,
            row: Vec::new(),
            values: Vec::new(),
            new_values: Vec::new(),
            image: image.to_vec(),
        };

        // Deleted after the conflict was found: the snapshot still sees what conflicted.
        write(None);
        check_visible(&mut ex, &td, &conflict(b"old")).unwrap();
        // A version from after the snapshot is not visible, whatever became of the row since.
        let error = check_visible(&mut ex, &td, &conflict(b"new")).unwrap_err();
        assert_eq!(error.sqlstate, SqlState::SERIALIZATION_FAILURE);
        // A row found in neither view was never seen, so its absence does not make it visible.
        let error = check_newest_visible(&mut ex, &td, 99).unwrap_err();
        assert_eq!(error.sqlstate, SqlState::SERIALIZATION_FAILURE);
        drop(engine);
        let _ = std::fs::remove_file(&path);
    }
}
