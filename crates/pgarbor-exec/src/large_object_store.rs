//! Backend descriptor table, access checks, and page I/O helpers for large objects.
//! Split from `large_object.rs`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Bound;

use pgarbor_catalog::acl::{effective_acl, privilege_mask_of, AclObject, RoleGraph};
use pgarbor_catalog::large_object::{self as lo, Meta, MAX_SIZE, PAGE_SIZE};
use pgarbor_catalog::model::acl_mode;
use pgarbor_common::{KvIter, KvRead, Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::{FrozenView, WaitPolicy};

use crate::ddl_driver::run_ddl;
use crate::runtime::Executor;
use crate::txn::ExecTxn;

use super::{AsOfStatement, INV_READ, INV_WRITE, MAX_RESULT};

/// What a read-only descriptor reads: the object as of its opening. Pages are loaded on demand.
#[derive(Clone)]
struct Frozen {
    size: u64,
    /// `None` when the transaction adapter cannot take snapshots.
    at: Option<FrozenView>,
}

/// The transaction's data as of a [`FrozenView`].
struct AsOf<'a> {
    txn: &'a dyn ExecTxn,
    at: &'a FrozenView,
}

impl KvRead for AsOf<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let found = self.txn.scan_frozen(self.at, Bound::Included(key), Bound::Included(key))?;
        Ok(found.into_iter().next().map(|(_, value)| value))
    }
    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        Ok(Box::new(self.txn.scan_frozen(self.at, lower, upper)?.into_iter().map(Ok)))
    }
}

/// Which state of an object a read sees.
#[derive(Clone, Copy)]
pub(super) enum Source {
    /// The transaction's latest writes.
    Latest,
    /// What the running statement sees ([`AsOfStatement`]).
    Statement,
    /// What the read-only descriptor saw when it was opened.
    Opened(i32),
}

pub(super) struct Descriptor {
    pub(super) oid: Oid,
    pub(super) offset: u64,
    writable: bool,
    /// Savepoint nesting at open (or the level it was released into).
    depth: usize,
    frozen: Option<Frozen>,
}

#[derive(Default)]
pub(super) struct Backend {
    txn: u64,
    savepoints: Vec<String>,
    pub(super) descriptors: Vec<Option<Descriptor>>,
}

thread_local! {
    static BACKENDS: RefCell<HashMap<i32, Backend>> = RefCell::new(HashMap::new());
}

pub fn savepoint(pid: i32, name: &str) {
    BACKENDS.with(|b| b.borrow_mut().entry(pid).or_default().savepoints.push(name.to_string()));
}

fn unwind(pid: i32, name: &str, rollback: bool) {
    BACKENDS.with(|b| {
        let mut backends = b.borrow_mut();
        let Some(backend) = backends.get_mut(&pid) else { return };
        let Some(level) = backend.savepoints.iter().rposition(|s| s == name) else { return };
        // ROLLBACK TO keeps the savepoint itself; RELEASE removes it.
        backend.savepoints.truncate(level + usize::from(rollback));
        for slot in &mut backend.descriptors {
            if let Some(d) = slot
                && d.depth > level
            {
                if rollback {
                    *slot = None;
                } else {
                    d.depth = level;
                }
            }
        }
    });
}

pub fn release(pid: i32, name: &str) {
    unwind(pid, name, false);
}

pub fn rollback_to(pid: i32, name: &str) {
    unwind(pid, name, true);
}

/// The level of a PL/pgSQL exception block; SQL cannot spell an empty savepoint name.
const BLOCK_LEVEL: &str = "";

pub(crate) fn begin_block(pid: i32) {
    savepoint(pid, BLOCK_LEVEL);
}

/// Leave the innermost block level, closing what it opened when it rolled back.
pub(crate) fn end_block(pid: i32, rolled_back: bool) {
    if rolled_back {
        rollback_to(pid, BLOCK_LEVEL);
    }
    release(pid, BLOCK_LEVEL);
}

pub fn end_transaction(pid: i32) {
    BACKENDS.with(|b| b.borrow_mut().remove(&pid));
}

/// Run `f` on this backend's descriptor state for the current transaction.
pub(super) fn with_backend<T>(ex: &mut Executor, f: impl FnOnce(&mut Backend) -> T) -> T {
    let pid = ex.cx.se.services.backend_pid();
    let txn = ex.txn().txn_id();
    BACKENDS.with(|b| {
        let mut backends = b.borrow_mut();
        let backend = backends.entry(pid).or_default();
        if backend.txn != txn {
            // Savepoints are recorded before the first function call of the transaction, so only
            // descriptors left by an earlier transaction are stale.
            backend.descriptors.clear();
            backend.txn = txn;
        }
        f(backend)
    })
}

pub(super) fn invalid_parameter(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message.into())
}

pub(super) fn bad_descriptor(fd: i32) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("invalid large-object descriptor: {fd}"))
}

pub(super) fn with_descriptor<T>(ex: &mut Executor, fd: i32, f: impl FnOnce(&mut Descriptor) -> Result<T>) -> Result<T> {
    with_backend(ex, |b| {
        let d = usize::try_from(fd).ok().and_then(|i| b.descriptors.get_mut(i)).and_then(Option::as_mut);
        f(d.ok_or_else(|| bad_descriptor(fd))?)
    })
}

/// `(oid, offset, writable)` of an open descriptor.
pub(super) fn descriptor(ex: &mut Executor, fd: i32) -> Result<(Oid, u64, bool)> {
    with_descriptor(ex, fd, |d| Ok((d.oid, d.offset, d.writable)))
}

pub(super) fn writable_descriptor(ex: &mut Executor, fd: i32) -> Result<(Oid, u64)> {
    let (oid, offset, writable) = descriptor(ex, fd)?;
    if !writable {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("large object descriptor {fd} was not opened for writing"),
        ));
    }
    Ok((oid, offset))
}

pub(super) fn meta(ex: &mut Executor, oid: Oid) -> Result<Meta> {
    lo::get(&*ex.cx.txn, oid)?.ok_or_else(|| lo::does_not_exist(oid))
}

/// Lock the object's metadata entry, so that writers of one object take turns.
pub(super) fn lock_meta(ex: &mut Executor, oid: Oid) -> Result<Meta> {
    ex.txn().lock_and_read_latest(&lo::meta_key(oid), LockMode::ForUpdate, WaitPolicy::Block)?;
    meta(ex, oid)
}

pub(super) fn has_owner_rights(ex: &Executor, owner: Oid) -> Result<bool> {
    let env = &ex.cx.se.env;
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let user = env.current_user();
    Ok(graph.is_superuser(user) || graph.has_privs_of_role(user, owner)?)
}

/// The caller needs every privilege in `mode` on the object. Reads alone go by what the statement sees.
pub(super) fn require_access(ex: &mut Executor, oid: Oid, mode: u32) -> Result<Meta> {
    let (meta, acl) = if mode == acl_mode::SELECT {
        let seen = AsOfStatement::new(&*ex.cx);
        (lo::get(&seen, oid)?.ok_or_else(|| lo::does_not_exist(oid))?, lo::get_acl(&seen, oid)?)
    } else {
        (meta(ex, oid)?, lo::get_acl(&*ex.cx.txn, oid)?)
    };
    let acl = effective_acl(AclObject::LargeObject, meta.owner, acl.as_ref())?;
    let env = &ex.cx.se.env;
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let user = env.current_user();
    // The predefined data roles hold nothing on a large object.
    let held = |bit: u32| {
        mode & bit == 0 || privilege_mask_of(AclObject::LargeObject, &graph, user, meta.owner, &acl, bit, false).is_ok_and(|mask| mask == bit)
    };
    // PG inv_open: `lo_compat_privileges` skips the open-time SELECT and UPDATE checks.
    if graph.is_superuser(user) || ex.cx.se.guc.get_bool("lo_compat_privileges") || (held(acl_mode::SELECT) && held(acl_mode::UPDATE)) {
        return Ok(meta);
    }
    Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied for large object {oid}")))
}

/// Create large object `requested`, or one with a fresh OID when it is 0.
pub(super) fn create(ex: &mut Executor, requested: Oid, command: &str) -> Result<Oid> {
    ex.txn().check_writable(command)?;
    let oid = if requested != 0 {
        requested
    } else {
        loop {
            // A backend-independent counter that never hands out a number twice.
            let id = ex.txn().alloc_rowids(lo::CLASS_ID, 1)?.start;
            let candidate = u32::try_from(id)
                .ok()
                .and_then(|id| id.checked_add(16383))
                .ok_or_else(|| PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "out of large object OIDs"))?;
            if lo::get(&*ex.cx.txn, candidate)?.is_none() {
                break candidate;
            }
        }
    };
    ex.txn().lock_and_read_latest(&lo::meta_key(oid), LockMode::ForUpdate, WaitPolicy::Block)?;
    if lo::get(&*ex.cx.txn, oid)?.is_some() {
        return Err(PgError::new(
            SqlState::UNIQUE_VIOLATION,
            "duplicate key value violates unique constraint \"pg_largeobject_metadata_oid_index\"",
        )
        .with_detail(format!("Key (oid)=({oid}) already exists."))
        .with_table("pg_catalog", "pg_largeobject_metadata")
        .with_constraint("pg_largeobject_metadata_oid_index"));
    }
    let owner = ex.cx.se.env.current_user();
    lo::put(ex.txn(), oid, Meta { owner, size: 0 })?;
    if lo::get_acl(&*ex.cx.txn, oid)?.is_some() {
        // Left by an object of this OID that an earlier version removed without its ACL.
        lo::put_acl(ex.txn(), oid, None)?;
    }
    if ex.cx.se.env.snapshot().default_acls().any(|d| d.objtype == b'L') {
        run_ddl(ex.cx, |d| d.apply_large_object_default_acl(oid, owner))?;
    }
    Ok(oid)
}

fn read_pages(ex: &mut Executor, oid: Oid, source: Source, first: u64, last: u64) -> Result<Vec<(u64, Vec<u8>)>> {
    match source {
        Source::Opened(fd) => match with_descriptor(ex, fd, |d| Ok(d.frozen.as_ref().and_then(|f| f.at.clone())))? {
            Some(at) => lo::pages(&AsOf { txn: &*ex.cx.txn, at: &at }, oid, first, last),
            None => lo::pages(&*ex.cx.txn, oid, first, last),
        },
        Source::Statement => lo::pages(&AsOfStatement::new(&*ex.cx), oid, first, last),
        Source::Latest => lo::pages(&*ex.cx.txn, oid, first, last),
    }
}

/// Up to `len` bytes from `offset` of an object `size` bytes long.
pub(super) fn read(ex: &mut Executor, oid: Oid, source: Source, size: u64, offset: u64, len: u64) -> Result<Vec<u8>> {
    let len = len.min(size.saturating_sub(offset));
    if len == 0 {
        return Ok(Vec::new());
    }
    if len > MAX_RESULT {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "large object read request is too large"));
    }
    let mut out = vec![0u8; usize::try_from(len).map_err(|_| PgError::internal("large object read size"))?];
    let end = offset + len;
    for (page, data) in read_pages(ex, oid, source, offset / PAGE_SIZE, (end - 1) / PAGE_SIZE)? {
        let start = page * PAGE_SIZE;
        let from = offset.max(start);
        let to = end.min(start + data.len() as u64);
        if from < to {
            let source = data.get((from - start) as usize..(to - start) as usize);
            let target = out.get_mut((from - offset) as usize..(to - offset) as usize);
            match (source, target) {
                (Some(source), Some(target)) => target.copy_from_slice(source),
                _ => return Err(PgError::internal("large object page bounds")),
            }
        }
    }
    Ok(out)
}

fn stored_page(ex: &mut Executor, oid: Oid, page: u64) -> Result<Option<Vec<u8>>> {
    ex.cx.txn.get(&lo::page_key(oid, page))
}

/// Write `data` at `offset`; the caller has checked the bounds and holds the object's lock.
pub(super) fn write(ex: &mut Executor, oid: Oid, meta: Meta, offset: u64, data: &[u8]) -> Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let mut at = offset;
    let mut rest = data;
    while !rest.is_empty() {
        ex.txn().check_interrupts()?;
        let page = at / PAGE_SIZE;
        let within = (at % PAGE_SIZE) as usize;
        let n = rest.len().min(PAGE_SIZE as usize - within);
        let (head, tail) = rest.split_at(n);
        let mut bytes = stored_page(ex, oid, page)?.unwrap_or_default();
        if bytes.len() < within + n {
            bytes.resize(within + n, 0);
        }
        match bytes.get_mut(within..within + n) {
            Some(target) => target.copy_from_slice(head),
            None => return Err(PgError::internal("large object page bounds")),
        }
        ex.txn().put(&lo::page_key(oid, page), &bytes)?;
        at += n as u64;
        rest = tail;
    }
    lo::put(ex.txn(), oid, Meta { size: meta.size.max(at), ..meta })
}

pub(super) fn truncate(ex: &mut Executor, oid: Oid, meta: Meta, len: u64) -> Result<()> {
    let page = len / PAGE_SIZE;
    for key in lo::page_keys(&*ex.cx.txn, oid, page + 1)? {
        ex.txn().delete(&key)?;
    }
    // PostgreSQL leaves a page ending exactly at the new length, even an empty one.
    let mut bytes = stored_page(ex, oid, page)?.unwrap_or_default();
    bytes.resize((len % PAGE_SIZE) as usize, 0);
    ex.txn().put(&lo::page_key(oid, page), &bytes)?;
    lo::put(ex.txn(), oid, Meta { size: len, ..meta })
}

pub(super) fn open(ex: &mut Executor, oid: Oid, mode: i32) -> Result<i32> {
    let writable = mode & INV_WRITE != 0;
    if writable {
        ex.txn().check_writable("lo_open(INV_WRITE)")?;
    } else if mode & INV_READ == 0 {
        return Err(invalid_parameter(format!("invalid flags for opening a large object: {mode}")));
    }
    let mode = if writable { acl_mode::SELECT | acl_mode::UPDATE } else { acl_mode::SELECT };
    let meta = require_access(ex, oid, mode)?;
    let frozen = if writable {
        None
    } else {
        Some(Frozen { size: meta.size, at: ex.txn().freeze()? })
    };
    Ok(with_backend(ex, |b| {
        let depth = b.savepoints.len();
        let d = Some(Descriptor { oid, offset: 0, writable, depth, frozen });
        let fd = b.descriptors.iter().position(Option::is_none).unwrap_or(b.descriptors.len());
        match b.descriptors.get_mut(fd) {
            Some(slot) => *slot = d,
            None => b.descriptors.push(d),
        }
        i32::try_from(fd).unwrap_or(i32::MAX)
    }))
}

/// The size a descriptor sees, and the descriptor to read frozen pages from.
pub(super) fn view(ex: &mut Executor, fd: i32) -> Result<(u64, Option<i32>)> {
    let (oid, frozen) = with_descriptor(ex, fd, |d| Ok((d.oid, d.frozen.as_ref().map(|f| f.size))))?;
    Ok(match frozen {
        Some(size) => (size, Some(fd)),
        None => (meta(ex, oid)?.size, None),
    })
}

pub(super) fn seek(ex: &mut Executor, fd: i32, offset: i64, whence: i32) -> Result<u64> {
    let (_, current, _) = descriptor(ex, fd)?;
    let base = match whence {
        0 => 0,
        1 => current,
        2 => view(ex, fd)?.0,
        _ => return Err(invalid_parameter(format!("invalid whence setting: {whence}"))),
    };
    let target = i128::from(base) + i128::from(offset);
    let target = u64::try_from(target)
        .ok()
        .filter(|t| *t <= MAX_SIZE)
        .ok_or_else(|| invalid_parameter(format!("invalid large object seek target: {target}")))?;
    with_descriptor(ex, fd, |d| {
        d.offset = target;
        Ok(target)
    })
}
