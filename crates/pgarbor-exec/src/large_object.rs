//! `lo_*` / `loread` / `lowrite` (after `be-fsstubs.c` and `inv_api.c`), the `pg_largeobject*`
//! catalog rows and large-object DDL. Storage layout: `pgarbor_catalog::large_object`.
//!
//! Descriptors are per backend and live until their transaction ends; those opened inside a
//! subtransaction close when it is rolled back. As in PostgreSQL, a descriptor opened without
//! `INV_WRITE` keeps reading the object as it was when opened.

use std::ops::Bound;

use pgarbor_catalog::builtin::system_rels::relid;
use pgarbor_catalog::large_object::{self as lo, MAX_SIZE};
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::model::common::DescriptionKey;
use pgarbor_catalog::sysfuncs::privs;
use pgarbor_common::{KvIter, KvRead, Oid, PgError, Result, SqlState};
use pgarbor_core::overlay::ReadView;
use pgarbor_sql::ir::LargeObjectChange;
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_objects::ddl_command;
use crate::result::ExecResult;
use crate::runtime::Executor;
use crate::txn::ExecTxn;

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

#[path = "large_object_store.rs"]
mod store;
pub use store::{end_transaction, release, rollback_to, savepoint};
pub(crate) use store::{begin_block, end_block};
use store::{
    bad_descriptor, create, descriptor, has_owner_rights, invalid_parameter, lock_meta, meta, open, read,
    require_access, seek, truncate, view, with_backend, with_descriptor, writable_descriptor, write, Source,
};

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

#[path = "large_object_file.rs"]
mod file;
use file::{create_server_file, file_error, server_file_name, server_path, FILE_CHUNK};
pub(crate) use file::{create_unless_database, unidentified_file, Created};
#[cfg(test)]
use file::create_identified;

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
            Ok(Datum::Bytea(out))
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
            Ok(Datum::Bytea(read(ex, oid, Source::Statement, meta.size, offset, len)?))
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
    let has_catalog_rows = {
        let snap = ex.cx.se.env.snapshot();
        snap.description(&comment).is_some()
            || snap.data().seclabels.keys().any(|k| k.target.classoid == lo::CLASS_ID && k.target.objoid == oid)
    };
    if has_catalog_rows {
        // Removing the comment or security labels changes the catalog.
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
            out.push(vec![Datum::Oid(oid), Datum::Int4(page), Datum::Bytea(data)]);
        }
    }
    Ok(Some(out))
}

#[cfg(test)]
#[path = "large_object_tests.rs"]
mod tests;
