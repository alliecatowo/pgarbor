//! `lo_*` / `loread` / `lowrite` (after `be-fsstubs.c` and `inv_api.c`), the `pg_largeobject*`
//! catalog rows and large-object DDL. Storage layout: `pgarbor_catalog::large_object`.
//!
//! Descriptors are per backend and live until their transaction ends; those opened inside a
//! subtransaction close when it is rolled back. As in PostgreSQL, a descriptor opened without
//! `INV_WRITE` keeps reading the object as it was when opened.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};

use pgarbor_catalog::acl::{effective_acl, privilege_mask_of, AclObject, RoleGraph};
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::sysfuncs::privs;
use pgarbor_catalog::large_object::{self as lo, MAX_SIZE, Meta, PAGE_SIZE};
use pgarbor_catalog::model::common::DescriptionKey;
use pgarbor_catalog::builtin::system_rels::relid;
use pgarbor_common::{KvIter, KvRead, KvWrite, Oid, PgError, Result, SqlState};
use pgarbor_core::overlay::ReadView;
use pgarbor_core::FrozenView;
use pgarbor_sql::ir::LargeObjectChange;
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_objects::ddl_command;
use crate::result::ExecResult;
use crate::runtime::Executor;
use crate::txn::ExecTxn;
use pgarbor_core::WaitPolicy;
use pgarbor_core::locks::LockMode;

const INV_WRITE: i32 = 0x2_0000;
const INV_READ: i32 = 0x4_0000;
/// Largest value a function may return (`MaxAllocSize` less the varlena header).
const MAX_RESULT: u64 = 0x3fff_ffff - 4;

const NAMES: &[&str] = &[
    "lo_creat", "lo_create", "lo_open", "lo_close", "loread", "lowrite", "lo_lseek", "lo_lseek64",
    "lo_tell", "lo_tell64", "lo_truncate", "lo_truncate64", "lo_unlink", "lo_from_bytea", "lo_get",
    "lo_put", "has_largeobject_privilege", "lo_import", "lo_export",
    // Only the executor can tell whether a large object exists.
    "pg_get_object_address",
];

pub(crate) fn handles(name: &str) -> bool {
    NAMES.contains(&name)
}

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

/// The data as the running statement reads it: without the statement's own writes when it keeps a read view
/// ([`writes`]), as PostgreSQL's active snapshot shows it.
pub(crate) struct AsOfStatement<'a> {
    txn: &'a dyn ExecTxn,
    view: Option<&'a ReadView>,
}

impl<'a> AsOfStatement<'a> {
    pub(crate) fn new(cx: &'a ExecContext<'_>) -> AsOfStatement<'a> {
        AsOfStatement { txn: &*cx.txn, view: cx.stmt.view.as_ref() }
    }
    /// The transaction's latest writes, the running statement's included.
    pub(crate) fn latest(txn: &'a dyn ExecTxn) -> AsOfStatement<'a> {
        AsOfStatement { txn, view: None }
    }
}

impl KvRead for AsOfStatement<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.view {
            Some(view) => self.txn.view_get(view, key),
            None => self.txn.get(key),
        }
    }
    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        match self.view {
            Some(view) => Ok(Box::new(self.txn.view_scan_vec(view, lower, upper, usize::MAX)?.into_iter().map(Ok))),
            None => self.txn.scan(lower, upper),
        }
    }
}

/// Does the built-in function `func` create, change or remove large objects? A statement that calls one keeps a
/// read view, so what it reads through [`AsOfStatement`] stays as it was when the statement started.
pub(crate) fn writes(func: Oid) -> bool {
    pgarbor_types::catalog_data::builtin_proc(func).is_some_and(|p| {
        matches!(
            p.name,
            "lo_creat" | "lo_create" | "lo_from_bytea" | "lo_import" | "lo_unlink" | "lo_put" | "lowrite" | "lo_truncate" | "lo_truncate64"
        )
    })
}

/// Which state of an object a read sees.
#[derive(Clone, Copy)]
enum Source {
    /// The transaction's latest writes.
    Latest,
    /// What the running statement sees ([`AsOfStatement`]).
    Statement,
    /// What the read-only descriptor saw when it was opened.
    Opened(i32),
}

struct Descriptor {
    oid: Oid,
    offset: u64,
    writable: bool,
    /// Savepoint nesting at open (or the level it was released into).
    depth: usize,
    frozen: Option<Frozen>,
}

#[derive(Default)]
struct Backend {
    txn: u64,
    savepoints: Vec<String>,
    descriptors: Vec<Option<Descriptor>>,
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
fn with_backend<T>(ex: &mut Executor, f: impl FnOnce(&mut Backend) -> T) -> T {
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

fn invalid_parameter(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message.into())
}

fn bad_descriptor(fd: i32) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("invalid large-object descriptor: {fd}"))
}

fn with_descriptor<T>(ex: &mut Executor, fd: i32, f: impl FnOnce(&mut Descriptor) -> Result<T>) -> Result<T> {
    with_backend(ex, |b| {
        let d = usize::try_from(fd).ok().and_then(|i| b.descriptors.get_mut(i)).and_then(Option::as_mut);
        f(d.ok_or_else(|| bad_descriptor(fd))?)
    })
}

/// `(oid, offset, writable)` of an open descriptor.
fn descriptor(ex: &mut Executor, fd: i32) -> Result<(Oid, u64, bool)> {
    with_descriptor(ex, fd, |d| Ok((d.oid, d.offset, d.writable)))
}

fn writable_descriptor(ex: &mut Executor, fd: i32) -> Result<(Oid, u64)> {
    let (oid, offset, writable) = descriptor(ex, fd)?;
    if !writable {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("large object descriptor {fd} was not opened for writing"),
        ));
    }
    Ok((oid, offset))
}

fn meta(ex: &mut Executor, oid: Oid) -> Result<Meta> {
    lo::get(&*ex.cx.txn, oid)?.ok_or_else(|| lo::does_not_exist(oid))
}

/// Lock the object's metadata entry, so that writers of one object take turns.
fn lock_meta(ex: &mut Executor, oid: Oid) -> Result<Meta> {
    ex.txn().lock_and_read_latest(&lo::meta_key(oid), LockMode::ForUpdate, WaitPolicy::Block)?;
    meta(ex, oid)
}

fn has_owner_rights(ex: &Executor, owner: Oid) -> Result<bool> {
    let env = &ex.cx.se.env;
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let user = env.current_user();
    Ok(graph.is_superuser(user) || graph.has_privs_of_role(user, owner)?)
}

/// The caller needs every privilege in `mode` on the object. Reads alone go by what the statement sees.
fn require_access(ex: &mut Executor, oid: Oid, mode: u32) -> Result<Meta> {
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
fn create(ex: &mut Executor, requested: Oid, command: &str) -> Result<Oid> {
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
fn read(ex: &mut Executor, oid: Oid, source: Source, size: u64, offset: u64, len: u64) -> Result<Vec<u8>> {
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
fn write(ex: &mut Executor, oid: Oid, meta: Meta, offset: u64, data: &[u8]) -> Result<()> {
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

fn truncate(ex: &mut Executor, oid: Oid, meta: Meta, len: u64) -> Result<()> {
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

fn open(ex: &mut Executor, oid: Oid, mode: i32) -> Result<i32> {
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
fn view(ex: &mut Executor, fd: i32) -> Result<(u64, Option<i32>)> {
    let (oid, frozen) = with_descriptor(ex, fd, |d| Ok((d.oid, d.frozen.as_ref().map(|f| f.size))))?;
    Ok(match frozen {
        Some(size) => (size, Some(fd)),
        None => (meta(ex, oid)?.size, None),
    })
}

fn seek(ex: &mut Executor, fd: i32, offset: i64, whence: i32) -> Result<u64> {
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

/// `lo_lseek` / `lo_tell` return int4.
fn narrow(function: &str, fd: i32, position: u64) -> Result<Datum> {
    i32::try_from(position).map(Datum::Int4).map_err(|_| {
        PgError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("{function} result out of range for large-object descriptor {fd}"),
        )
    })
}

fn write_bounds(offset: u64, len: usize) -> Result<()> {
    if offset.saturating_add(len as u64) > MAX_SIZE {
        return Err(invalid_parameter(format!("invalid large object write request size: {len}")));
    }
    Ok(())
}

fn void() -> Datum {
    Datum::Text(String::new())
}

fn int(args: &[Datum], i: usize) -> Result<i64> {
    match args.get(i) {
        Some(Datum::Int4(v)) => Ok(i64::from(*v)),
        Some(Datum::Int8(v)) => Ok(*v),
        _ => Err(PgError::internal("large object function expects an integer")),
    }
}

fn int4(args: &[Datum], i: usize) -> Result<i32> {
    i32::try_from(int(args, i)?).map_err(|_| PgError::internal("large object function expects int4"))
}

fn oid_arg(args: &[Datum], i: usize) -> Result<Oid> {
    match args.get(i) {
        Some(Datum::Oid(v)) => Ok(*v),
        _ => Err(PgError::internal("large object function expects an oid")),
    }
}

fn bytea(args: &[Datum], i: usize) -> Result<&[u8]> {
    match args.get(i) {
        Some(Datum::Bytea(v)) => Ok(v),
        _ => Err(PgError::internal("large object function expects bytea")),
    }
}

/// Longest file name PostgreSQL passes to the system (`MAXPGPATH` less the terminator); it cuts longer ones.
const MAX_PATH_LEN: usize = 1023;

/// Bytes `lo_import` and `lo_export` hold of a server file and its object at a time: whole pages.
const FILE_CHUNK: u64 = 32 * PAGE_SIZE;

/// The server file name in argument `i`.
fn server_file_name(args: &[Datum], i: usize) -> Result<&str> {
    let Some(Datum::Text(name)) = args.get(i) else {
        return Err(PgError::internal("large object file function expects a path"));
    };
    let mut end = name.len().min(MAX_PATH_LEN);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    Ok(&name[..end])
}

/// Where the server file `name` is on the host. As in PostgreSQL a relative name starts in the data
/// directory, which is the directory of the database file (amendment exec-large-object-files). The error
/// is what `action` on the name meets in a database without a file, whose data directory is empty.
fn server_path(ex: &Executor, name: &str, action: &str) -> Result<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let missing = || Err(file_error(action, name, &std::io::ErrorKind::NotFound.into()));
    if name.is_empty() {
        return missing();
    }
    if let Some(directory) = ex.cx.se.services.database_file().as_deref().and_then(Path::parent) {
        return Ok(directory.join(path));
    }
    let mut components = path.components().filter(|c| *c != Component::CurDir);
    match (components.next(), components.next()) {
        (None, _) if action == "open" => Err(file_error("read", name, &std::io::ErrorKind::IsADirectory.into())),
        (None, _) => Err(file_error(action, name, &std::io::ErrorKind::IsADirectory.into())),
        (Some(Component::Normal(_)), None) if action == "create" => {
            Err(PgError::unimplemented("EXE-06", "creating a server file in the data directory of an in-memory database"))
        }
        (Some(Component::Normal(_)), _) => missing(),
        _ => Err(PgError::unimplemented("EXE-06", "a server file relative to the data directory of an in-memory database")),
    }
}

/// Creates or truncates the server file `name`, except the open database itself: PostgreSQL keeps no
/// single file whose loss is the loss of the cluster, and truncating this one would be just that.
fn create_server_file(ex: &Executor, name: &str) -> Result<std::fs::File> {
    let path = server_path(ex, name, "create")?;
    match create_unless_database(&path, ex.cx.se.services.database_file().as_deref()) {
        Ok(Created::File(file)) => Ok(file),
        Ok(Created::IsDatabase) => Err(PgError::new(
            SqlState::OBJECT_IN_USE,
            format!("could not create server file \"{name}\": it is the open database"),
        )),
        Ok(Created::Unidentified) => Err(unidentified_file()),
        Err(e) => Err(file_error("create", name, &e)),
    }
}

/// What became of a server file that was to be created.
pub(crate) enum Created {
    File(std::fs::File),
    /// The path is the open database, under whatever name.
    IsDatabase,
    /// The path exists, and this system cannot tell whether it is the open database.
    Unidentified,
}

pub(crate) fn unidentified_file() -> PgError {
    PgError::unimplemented("EXE-06", "writing over an existing server file on this system")
}

/// Whether the opened file `target` is the file `database`.
type SameFile = fn(&std::fs::Metadata, &Path) -> bool;

/// [`std::fs::File::create`], unless `path` is the file `database`.
pub(crate) fn create_unless_database(path: &Path, database: Option<&Path>) -> std::io::Result<Created> {
    create_identified(path, database, SAME_FILE)
}

/// The file is opened as it is and emptied only once it is known to be another one. Without `same_file`
/// that cannot be known of a file that exists (a hard link has a path of its own), so only a new file is
/// taken while there is a database to lose.
fn create_identified(path: &Path, database: Option<&Path>, same_file: Option<SameFile>) -> std::io::Result<Created> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    if database.is_some() && same_file.is_none() {
        return match options.create_new(true).open(path) {
            Ok(file) => Ok(Created::File(file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Created::Unidentified),
            Err(e) => Err(e),
        };
    }
    let file = options.open(path)?;
    let target = file.metadata()?;
    if let (Some(database), Some(same_file)) = (database, same_file)
        && same_file(&target, database)
    {
        return Ok(Created::IsDatabase);
    }
    // Opening with truncation leaves devices and pipes alone; `set_len` would fail on them.
    if target.is_file() {
        file.set_len(0)?;
    }
    Ok(Created::File(file))
}

#[cfg(unix)]
const SAME_FILE: Option<SameFile> = Some(|target, database| {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(database).is_ok_and(|d| (d.dev(), d.ino()) == (target.dev(), target.ino()))
});

#[cfg(not(unix))]
const SAME_FILE: Option<SameFile> = None;

/// PG `errcode_for_file_access`, with the system's message without Rust's `(os error N)`.
fn file_error(action: &str, path: &str, e: &std::io::Error) -> PgError {
    use std::io::ErrorKind as Kind;
    let code = match e.kind() {
        Kind::NotFound => SqlState::UNDEFINED_FILE,
        Kind::PermissionDenied | Kind::ReadOnlyFilesystem => SqlState::INSUFFICIENT_PRIVILEGE,
        Kind::NotADirectory | Kind::IsADirectory => SqlState::WRONG_OBJECT_TYPE,
        Kind::InvalidFilename => SqlState::FILE_NAME_TOO_LONG,
        _ => return PgError::io(&format!("could not {action} server file \"{path}\""), e),
    };
    let text = e.to_string();
    // Without a system error behind it, the text is Rust's own.
    let reason = match e.raw_os_error() {
        Some(_) => text.split(" (os error").next().unwrap_or(&text),
        None if e.kind() == Kind::NotFound => "No such file or directory",
        None if e.kind() == Kind::IsADirectory => "Is a directory",
        None => &text,
    };
    PgError::new(code, format!("could not {action} server file \"{path}\": {reason}"))
}

/// Evaluate a large-object function (arguments already non-NULL: all are strict).
pub(crate) fn call(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
    match name {
        "has_largeobject_privilege" => {
            let env = &ex.cx.se.env;
            let lo_compat = ex.cx.se.guc.get_bool("lo_compat_privileges");
            privs::has_large_object_privilege(env, args, lo_compat, |oid, as_of_statement| {
                let kv = if as_of_statement { AsOfStatement::new(&*ex.cx) } else { AsOfStatement::latest(&*ex.cx.txn) };
                let Some(meta) = lo::get(&kv, oid)? else { return Ok(None) };
                Ok(Some((meta.owner, lo::get_acl(&kv, oid)?)))
            })
        }
        "pg_get_object_address" => {
            let cx = &*ex.cx;
            pgarbor_catalog::sysfuncs::object_address::object_address(&cx.se.env, args, &|oid| {
                Ok(lo::get(&AsOfStatement::latest(&*cx.txn), oid)?.is_some())
            })
        }
        "lo_import" => {
            let name = server_file_name(args, 0)?;
            let requested = if args.len() > 1 { oid_arg(args, 1)? } else { 0 };
            ex.txn().check_writable("lo_import()")?;
            let path = server_path(ex, name, "open")?;
            let mut file = std::fs::File::open(path).map_err(|e| file_error("open", name, &e))?;
            let oid = create(ex, requested, "lo_import()")?;
            let mut chunk = Vec::new();
            let mut offset = 0;
            loop {
                ex.txn().check_interrupts()?;
                chunk.clear();
                std::io::Read::read_to_end(&mut std::io::Read::take(&mut file, FILE_CHUNK), &mut chunk)
                    .map_err(|e| file_error("read", name, &e))?;
                if chunk.is_empty() {
                    break;
                }
                let meta = meta(ex, oid)?;
                write(ex, oid, meta, offset, &chunk)?;
                offset += chunk.len() as u64;
            }
            Ok(Datum::Oid(oid))
        }
        "lo_export" => {
            let oid = oid_arg(args, 0)?;
            let name = server_file_name(args, 1)?;
            let meta = require_access(ex, oid, acl_mode::SELECT)?;
            let mut file = create_server_file(ex, name)?;
            let mut offset = 0;
            while offset < meta.size {
                ex.txn().check_interrupts()?;
                let chunk = read(ex, oid, Source::Statement, meta.size, offset, FILE_CHUNK)?;
                if chunk.is_empty() {
                    break;
                }
                std::io::Write::write_all(&mut file, &chunk).map_err(|e| file_error("write", name, &e))?;
                offset += chunk.len() as u64;
            }
            Ok(Datum::Int4(1))
        }
        "lo_creat" => Ok(Datum::Oid(create(ex, 0, "lo_creat()")?)),
        "lo_create" => Ok(Datum::Oid(create(ex, oid_arg(args, 0)?, "lo_create()")?)),
        "lo_from_bytea" => {
            let data = bytea(args, 1)?;
            let oid = create(ex, oid_arg(args, 0)?, "lo_from_bytea()")?;
            let meta = meta(ex, oid)?;
            write(ex, oid, meta, 0, data)?;
            Ok(Datum::Oid(oid))
        }
        "lo_open" => Ok(Datum::Int4(open(ex, oid_arg(args, 0)?, int4(args, 1)?)?)),
        "lo_close" => {
            let fd = int4(args, 0)?;
            with_backend(ex, |b| {
                usize::try_from(fd)
                    .ok()
                    .and_then(|i| b.descriptors.get_mut(i))
                    .and_then(Option::take)
                    .map(|_| Datum::Int4(0))
                    .ok_or_else(|| bad_descriptor(fd))
            })
        }
        "loread" => {
            let fd = int4(args, 0)?;
            let len = u64::try_from(int(args, 1)?).unwrap_or(0);
            let (oid, offset, _) = descriptor(ex, fd)?;
            let (size, frozen) = view(ex, fd)?;
            let source = frozen.map_or(Source::Latest, Source::Opened);
            let out = read(ex, oid, source, size, offset, len)?;
            with_descriptor(ex, fd, |d| {
                d.offset += out.len() as u64;
                Ok(())
            })?;
            Ok(Datum::Bytea(out.into()))
        }
        "lowrite" => {
            let fd = int4(args, 0)?;
            let data = bytea(args, 1)?;
            ex.txn().check_writable("lowrite()")?;
            let (oid, offset) = writable_descriptor(ex, fd)?;
            write_bounds(offset, data.len())?;
            let meta = lock_meta(ex, oid)?;
            write(ex, oid, meta, offset, data)?;
            with_descriptor(ex, fd, |d| {
                d.offset += data.len() as u64;
                Ok(())
            })?;
            i32::try_from(data.len()).map(Datum::Int4).map_err(|_| PgError::internal("large object write size"))
        }
        "lo_lseek" => {
            let fd = int4(args, 0)?;
            narrow("lo_lseek", fd, seek(ex, fd, int(args, 1)?, int4(args, 2)?)?)
        }
        "lo_lseek64" => {
            let fd = int4(args, 0)?;
            Ok(Datum::Int8(seek(ex, fd, int(args, 1)?, int4(args, 2)?)? as i64))
        }
        "lo_tell" => {
            let fd = int4(args, 0)?;
            narrow("lo_tell", fd, descriptor(ex, fd)?.1)
        }
        "lo_tell64" => Ok(Datum::Int8(descriptor(ex, int4(args, 0)?)?.1 as i64)),
        "lo_truncate" | "lo_truncate64" => {
            let fd = int4(args, 0)?;
            let len = int(args, 1)?;
            ex.txn().check_writable(&format!("{name}()"))?;
            let (oid, _) = writable_descriptor(ex, fd)?;
            let len = u64::try_from(len)
                .ok()
                .filter(|l| *l <= MAX_SIZE)
                .ok_or_else(|| invalid_parameter(format!("invalid large object truncation target: {len}")))?;
            let meta = lock_meta(ex, oid)?;
            truncate(ex, oid, meta, len)?;
            Ok(Datum::Int4(0))
        }
        "lo_get" => {
            let oid = oid_arg(args, 0)?;
            let (offset, len) = if args.len() == 1 {
                (0, None)
            } else {
                let len = u64::try_from(int(args, 2)?)
                    .map_err(|_| invalid_parameter("requested length cannot be negative"))?;
                (int(args, 1)?, Some(len))
            };
            let meta = require_access(ex, oid, acl_mode::SELECT)?;
            let offset = u64::try_from(offset)
                .ok()
                .filter(|o| *o <= MAX_SIZE)
                .ok_or_else(|| invalid_parameter(format!("invalid large object seek target: {offset}")))?;
            let len = len.unwrap_or(u64::MAX);
            Ok(Datum::Bytea(read(ex, oid, Source::Statement, meta.size, offset, len)?.into()))
        }
        "lo_put" => {
            let oid = oid_arg(args, 0)?;
            let offset = int(args, 1)?;
            let data = bytea(args, 2)?;
            ex.txn().check_writable("lo_put()")?;
            // PG opens the object for writing, which also needs SELECT.
            require_access(ex, oid, acl_mode::SELECT | acl_mode::UPDATE)?;
            let offset = u64::try_from(offset)
                .ok()
                .filter(|o| *o <= MAX_SIZE)
                .ok_or_else(|| invalid_parameter(format!("invalid large object seek target: {offset}")))?;
            write_bounds(offset, data.len())?;
            let meta = lock_meta(ex, oid)?;
            write(ex, oid, meta, offset, data)?;
            Ok(void())
        }
        "lo_unlink" => {
            let oid = oid_arg(args, 0)?;
            ex.txn().check_writable("lo_unlink()")?;
            let meta = lock_meta(ex, oid)?;
            // PG be-fsstubs lo_unlink: `lo_compat_privileges` skips the ownership check.
            if !ex.cx.se.guc.get_bool("lo_compat_privileges") && !has_owner_rights(ex, meta.owner)? {
                return Err(PgError::new(
                    SqlState::INSUFFICIENT_PRIVILEGE,
                    format!("must be owner of large object {oid}"),
                ));
            }
            unlink(ex, oid)?;
            with_backend(ex, |b| {
                for slot in &mut b.descriptors {
                    if slot.as_ref().is_some_and(|d| d.oid == oid) {
                        *slot = None;
                    }
                }
            });
            Ok(Datum::Int4(1))
        }
        other => Err(PgError::internal(format!("{other} is not a large object function"))),
    }
}

fn unlink(ex: &mut Executor, oid: Oid) -> Result<()> {
    let comment = DescriptionKey { objoid: oid, classoid: lo::CLASS_ID, objsubid: 0 };
    if ex.cx.se.env.snapshot().description(&comment).is_some() {
        // Removing the comment changes the catalog.
        run_ddl(ex.cx, |d| d.unlink_large_object(oid))?;
        return Ok(());
    }
    lo::delete(ex.txn(), oid)
}

/// `ALTER LARGE OBJECT` / `COMMENT ON LARGE OBJECT`.
pub(crate) fn exec_ddl(cx: &mut ExecContext, oid: Oid, change: &LargeObjectChange) -> Result<ExecResult> {
    match change {
        LargeObjectChange::Comment(text) => {
            cx.txn.check_writable("COMMENT")?;
            ddl_command(cx, "COMMENT", |d| d.comment_on_large_object(oid, text.as_deref()))
        }
        LargeObjectChange::Owner(new_owner) => {
            cx.txn.check_writable("ALTER LARGE OBJECT")?;
            ddl_command(cx, "ALTER LARGE OBJECT", |d| d.alter_large_object_owner(oid, *new_owner))
        }
    }
}

/// Rows of `pg_largeobject_metadata` / `pg_largeobject`; `None` for any other relation.
pub(crate) fn catalog_rows(
    seen: &AsOfStatement,
    relation: Oid,
) -> Result<Option<Vec<Vec<Datum>>>> {
    if relation == relid::PG_LARGEOBJECT_METADATA {
        let rows = lo::list(seen)?;
        return Ok(Some(
            rows.into_iter()
                .map(|(oid, m)| {
                    let acl = lo::get_acl(seen, oid)?;
                    Ok(vec![Datum::Oid(oid), Datum::Oid(m.owner), lo::acl_datum(acl.as_ref())])
                })
                .collect::<Result<Vec<_>>>()?,
        ));
    }
    if relation != relid::PG_LARGEOBJECT {
        return Ok(None);
    }
    let mut out = Vec::new();
    for (oid, _) in lo::list(seen)? {
        seen.txn.check_interrupts()?;
        for (page, data) in lo::pages(seen, oid, 0, u64::MAX - 1)? {
            let page = i32::try_from(page).map_err(|_| PgError::corruption("large object page number"))?;
            out.push(vec![Datum::Oid(oid), Datum::Int4(page), Datum::Bytea(data.into())]);
        }
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a system that names no file identity a hard link of the database cannot be told from another file.
    #[test]
    fn without_a_file_identity_an_existing_file_is_not_written_over() {
        let dir = std::env::temp_dir().join(format!("pgarbor-create-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("directory");
        let (database, link, new) = (dir.join("db"), dir.join("link"), dir.join("new"));
        std::fs::write(&database, b"data").expect("database");
        std::fs::hard_link(&database, &link).expect("link");
        for path in [&database, &link] {
            let made = create_identified(path, Some(&database), None).expect("open");
            assert!(matches!(made, Created::Unidentified));
            assert_eq!(std::fs::read(&database).expect("read"), b"data");
        }
        assert!(matches!(create_identified(&new, Some(&database), None), Ok(Created::File(_))));
        // Without a database file there is nothing to protect.
        assert!(matches!(create_identified(&new, None, None), Ok(Created::File(_))));
        std::fs::remove_dir_all(&dir).expect("remove");
    }
}
